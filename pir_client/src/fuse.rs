//! Presents the export as a local filesystem using FUSE.
//!
//! Inode numbers are NFS file ids plus one (the FUSE root is inode 1, and the export's root has
//! file id 0).

use std::collections::HashMap;
use std::ffi::OsStr;
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};

use fuser::{
    Errno, FileAttr, FileType, Filesystem, Generation, INodeNo, LockOwner, OpenFlags, ReplyAttr,
    ReplyData, ReplyDirectory, ReplyEntry, ReplyWrite, Request, WriteFlags,
};
use nfs3::nfs3_xdr as nfs;
use pir_client::{root, Client, Result};

/// How long the kernel may cache attributes and names. There is only one client, so they never
/// change behind its back.
const TTL: Duration = Duration::from_secs(3600);

struct Node {
    handle: nfs::FileHandle,
    attr: FileAttr,
}

struct State {
    client: Client,
    /// Everything that has been looked up so far. Attributes are served from here, because a
    /// GETATTR call right before a read would tell the server which file the read is for.
    nodes: HashMap<INodeNo, Node>,
}

pub struct Fs(Mutex<State>);

fn convert(attrs: &nfs::FileAttributes) -> FileAttr {
    let time = |t: &nfs::NfsTime| UNIX_EPOCH + Duration::new(t.seconds.into(), t.nseconds);
    FileAttr {
        ino: INodeNo(attrs.fileid + 1),
        size: attrs.size,
        blocks: attrs.used / 512,
        atime: time(&attrs.atime),
        mtime: time(&attrs.mtime),
        ctime: time(&attrs.ctime),
        crtime: time(&attrs.ctime),
        kind: match attrs.r#type {
            nfs::FileType::Dir => FileType::Directory,
            _ => FileType::RegularFile,
        },
        perm: attrs.mode as u16,
        nlink: attrs.nlink,
        uid: attrs.uid,
        gid: attrs.gid,
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}

impl State {
    fn lookup(&mut self, parent: INodeNo, name: &OsStr) -> Result<FileAttr> {
        let dir = self
            .nodes
            .get(&parent)
            .ok_or("unknown inode")?
            .handle
            .clone();
        let (handle, attrs) = self.client.lookup(&dir, name)?;
        let attr = convert(&attrs);
        self.nodes.entry(attr.ino).or_insert(Node { handle, attr });
        Ok(self.nodes[&attr.ino].attr)
    }

    fn read(&mut self, ino: INodeNo, offset: u64, size: u32) -> Result<Vec<u8>> {
        let node = self.nodes.get(&ino).ok_or("unknown inode")?;
        let count = (size as u64).min(node.attr.size.saturating_sub(offset));
        self.client.read(&node.handle, offset, count as u32)
    }

    fn write(&mut self, ino: INodeNo, offset: u64, data: &[u8]) -> Result<()> {
        let node = self.nodes.get_mut(&ino).ok_or("unknown inode")?;
        self.client.write(&node.handle, offset, data)?;
        node.attr.size = node.attr.size.max(offset + data.len() as u64);
        Ok(())
    }

    fn readdir(&mut self, ino: INodeNo) -> Result<Vec<(FileAttr, std::ffi::OsString)>> {
        let dir = self.nodes.get(&ino).ok_or("unknown inode")?.handle.clone();
        let mut entries = Vec::new();
        // READDIR does not say what kind of file each entry is, so look each one up.
        for entry in self.client.readdir(&dir)? {
            entries.push((self.lookup(ino, &entry.name)?, entry.name));
        }
        Ok(entries)
    }
}

impl Fs {
    pub fn new(mut client: Client) -> Result<Self> {
        let node = Node {
            handle: root(),
            attr: convert(&client.getattr(&root())?),
        };
        let nodes = HashMap::from([(INodeNo::ROOT, node)]);
        Ok(Self(Mutex::new(State { client, nodes })))
    }
}

impl Filesystem for Fs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        match self.0.lock().unwrap().lookup(parent, name) {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(_) => reply.error(Errno::ENOENT),
        }
    }

    fn getattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: Option<fuser::FileHandle>,
        reply: ReplyAttr,
    ) {
        match self.0.lock().unwrap().nodes.get(&ino) {
            Some(node) => reply.attr(&TTL, &node.attr),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: fuser::FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        match self.0.lock().unwrap().read(ino, offset, size) {
            Ok(data) => reply.data(&data),
            Err(_) => reply.error(Errno::EIO),
        }
    }

    fn write(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: fuser::FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        match self.0.lock().unwrap().write(ino, offset, data) {
            Ok(()) => reply.written(data.len() as u32),
            Err(_) => reply.error(Errno::EIO),
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: fuser::FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let Ok(entries) = self.0.lock().unwrap().readdir(ino) else {
            return reply.error(Errno::EIO);
        };
        for (i, (attr, name)) in entries.iter().enumerate().skip(offset as usize) {
            if reply.add(attr.ino, i as u64 + 1, attr.kind, name) {
                break;
            }
        }
        reply.ok();
    }
}
