//! One of the two replicas of the PIR file server.
//!
//! The export directory is viewed as one flat array of `--blocks` fixed-size blocks: every
//! regular file owns a contiguous range of block numbers, assigned by walking the directory in
//! sorted order so that both replicas agree. A file handle is 16 bytes: the entry's index in
//! `State::entries`, then the number of its first block.

use std::fs;
use std::io;
use std::net::TcpListener;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};

use clap::Parser;
use nfs3::nfs3_xdr::{procedures::*, *};
use rpc_blocking::server::run_blocking_tcp_server;
use rpc_protocol::{server::*, Call};

/// How many blocks a PIR scan reads from a file at a time.
const CHUNK_BLOCKS: usize = 256;

#[derive(Parser)]
struct Cli {
    /// Directory to export. Both replicas must hold identical copies.
    dir: PathBuf,

    #[arg(long, default_value = "127.0.0.1:2049")]
    listen: String,

    #[arg(long, default_value_t = 4096)]
    block_size: u64,

    /// Total number of blocks in the PIR database. The client must use the same value.
    #[arg(long)]
    blocks: u64,

    /// Extra blocks reserved after each file, which it can grow into.
    #[arg(long, default_value_t = 0)]
    slack: u64,

    /// Print every PIR query that arrives, and the answer to it.
    #[arg(long)]
    verbose: bool,
}

struct Entry {
    path: PathBuf,
    /// None for directories.
    file: Option<fs::File>,
    start: u64,
    blocks: u64,
}

struct State {
    entries: Vec<Entry>,
    block_size: u64,
    blocks: u64,
    used: u64,
    verbose: bool,
}

impl State {
    fn add_dir(&mut self, path: &Path, slack: u64) -> io::Result<()> {
        self.entries.push(Entry {
            path: path.to_owned(),
            file: None,
            start: 0,
            blocks: 0,
        });

        let mut children = fs::read_dir(path)?
            .map(|child| Ok(child?.path()))
            .collect::<io::Result<Vec<_>>>()?;
        children.sort();

        for child in children {
            let file_type = fs::symlink_metadata(&child)?.file_type();
            if file_type.is_dir() {
                self.add_dir(&child, slack)?;
            } else if file_type.is_file() {
                let file = fs::File::options().read(true).write(true).open(&child)?;
                let blocks = file.metadata()?.len().div_ceil(self.block_size) + slack;
                self.entries.push(Entry {
                    path: child,
                    file: Some(file),
                    start: self.used,
                    blocks,
                });
                self.used += blocks;
            }
        }
        Ok(())
    }

    fn handle(&self, id: usize) -> FileHandle {
        let mut data = (id as u64).to_be_bytes().to_vec();
        data.extend(self.entries[id].start.to_be_bytes());
        FileHandle { data }
    }

    fn find(&self, handle: &FileHandle) -> Option<usize> {
        let id = u64::from_be_bytes(handle.data.get(..8)?.try_into().ok()?) as usize;
        (id < self.entries.len()).then_some(id)
    }

    fn attrs(&self, id: usize) -> PostOpAttr {
        let time = |seconds, nseconds| NfsTime {
            seconds: seconds as u32,
            nseconds: nseconds as u32,
        };
        let inner = fs::metadata(&self.entries[id].path)
            .ok()
            .map(|m| FileAttributes {
                r#type: if m.is_dir() {
                    FileType::Dir
                } else {
                    FileType::Reg
                },
                mode: m.mode() & 0o7777,
                nlink: m.nlink() as u32,
                uid: m.uid(),
                gid: m.gid(),
                size: m.len(),
                used: m.blocks() * 512,
                fileid: id as u64,
                atime: time(m.atime(), m.atime_nsec()),
                mtime: time(m.mtime(), m.mtime_nsec()),
                ctime: time(m.ctime(), m.ctime_nsec()),
                ..Default::default()
            });
        PostOpAttr { inner }
    }

    /// The server's half of a PIR read: the XOR of every block whose bit is set in `query`.
    /// Blocks past the end of a file count as zeros.
    fn pir_read(&self, query: &[u8]) -> io::Result<Vec<u8>> {
        let block_size = self.block_size as usize;
        let mut result = vec![0; block_size];
        let mut buf = vec![0; CHUNK_BLOCKS * block_size];

        for entry in &self.entries {
            let Some(file) = &entry.file else { continue };
            let size = file.metadata()?.len().min(entry.blocks * self.block_size);

            for offset in (0..size).step_by(buf.len()) {
                let len = (size - offset).min(buf.len() as u64) as usize;
                file.read_exact_at(&mut buf[..len], offset)?;

                for (i, block) in buf[..len].chunks(block_size).enumerate() {
                    let index = entry.start + offset / self.block_size + i as u64;
                    if query[(index / 8) as usize] >> (index % 8) & 1 == 1 {
                        result.iter_mut().zip(block).for_each(|(r, b)| *r ^= b);
                    }
                }
            }
        }
        Ok(result)
    }
}

/// A query as one character per block, for --verbose.
fn bits(query: &[u8], blocks: u64) -> String {
    (0..blocks)
        .map(|i| char::from(b'0' + (query[(i / 8) as usize] >> (i % 8) & 1)))
        .collect()
}

fn hex(block: &[u8]) -> String {
    block.iter().map(|byte| format!("{byte:02x} ")).collect()
}

/// Decodes the argument of a call, or returns GARBAGE_ARGS from the procedure.
macro_rules! args {
    ($call:expr, $type:ty) => {
        match <$type>::deserialize($call.arg) {
            Ok((args, _)) => args,
            Err(_) => return RpcResult::GarbageArgs,
        }
    };
}

fn getattr(call: &Call, state: &mut State) -> RpcResult {
    let args = args!(call, GetAttrArgs);

    let attrs = state
        .find(&args.object)
        .and_then(|id| state.attrs(id).inner);
    let result = match attrs {
        Some(obj_attributes) => GetAttrResult::Ok(GetAttrSuccess { obj_attributes }),
        None => GetAttrResult::Stale,
    };
    RpcResult::Success(result.serialize_alloc())
}

fn lookup(call: &Call, state: &mut State) -> RpcResult {
    let args = args!(call, LookupArgs);

    let found = state.find(&args.what.dir).and_then(|dir| {
        let path = state.entries[dir].path.join(&args.what.name);
        state.entries.iter().position(|entry| entry.path == path)
    });
    let result = match found {
        Some(id) => LookupResult::Ok(LookupResOK {
            object: state.handle(id),
            obj_attributes: state.attrs(id),
            dir_attributes: PostOpAttr::default(),
        }),
        None => LookupResult::NoEnt(Default::default()),
    };
    RpcResult::Success(result.serialize_alloc())
}

fn readdir(call: &Call, state: &mut State) -> RpcResult {
    let args = args!(call, ReaddirArgs);

    // The cookie of an entry is its id plus one, and the whole rest of the directory is returned
    // in one reply.
    let result = match state.find(&args.dir) {
        Some(dir) => {
            let entries = (args.cookie as usize..state.entries.len())
                .filter(|&id| state.entries[id].path.parent() == Some(&state.entries[dir].path))
                .map(|id| nfs3::nfs3_xdr::Entry {
                    fileid: id as u64,
                    name: state.entries[id].path.file_name().unwrap().to_owned(),
                    cookie: id as u64 + 1,
                })
                .collect();
            ReaddirResult::Ok(ReaddirResOK {
                dir_attributes: state.attrs(dir),
                cookieverf: CookieVerf::default(),
                reply: Dirlist { entries, eof: true },
            })
        }
        None => ReaddirResult::Stale(Default::default()),
    };
    RpcResult::Success(result.serialize_alloc())
}

/// The ordinary, non-private read, which is the baseline that PIR reads are compared to.
fn read(call: &Call, state: &mut State) -> RpcResult {
    let args = args!(call, ReadArgs);

    let file = state
        .find(&args.file)
        .and_then(|id| Some((id, state.entries[id].file.as_ref()?)));
    let result = match file {
        Some((id, file)) => {
            let size = file.metadata().map_or(0, |m| m.len());
            let count = (args.count as u64).min(size.saturating_sub(args.offset));
            let mut data = vec![0; count as usize];
            match file.read_exact_at(&mut data, args.offset) {
                Ok(()) => ReadResult::Ok(ReadResOk {
                    file_attributes: state.attrs(id),
                    count: count as u32,
                    eof: args.offset + count >= size,
                    data,
                }),
                Err(_) => ReadResult::Io(Default::default()),
            }
        }
        None => ReadResult::Stale(Default::default()),
    };
    RpcResult::Success(result.serialize_alloc())
}

fn write(call: &Call, state: &mut State) -> RpcResult {
    let args = args!(call, WriteArgs);

    let file = state
        .find(&args.file)
        .and_then(|id| Some((id, state.entries[id].file.as_ref()?)));
    let result = match file {
        Some((id, file)) => {
            let end = args.offset.saturating_add(args.data.len() as u64);
            if end > state.entries[id].blocks * state.block_size {
                // The file may not grow out of the blocks that were reserved for it.
                WriteResult::FBig(Default::default())
            } else if file.write_all_at(&args.data, args.offset).is_err() {
                WriteResult::Io(Default::default())
            } else {
                WriteResult::Ok(WriteResOk {
                    file_wcc: WccData {
                        before: PreOpAttr::default(),
                        after: state.attrs(id),
                    },
                    count: args.data.len() as u32,
                    committed: StableHow::UNSTABLE,
                    verf: WriteVerf::default(),
                })
            }
        }
        None => WriteResult::Stale(Default::default()),
    };
    RpcResult::Success(result.serialize_alloc())
}

fn pir_read(call: &Call, state: &mut State) -> RpcResult {
    let args = args!(call, PirReadArgs);

    if args.query.len() as u64 != state.blocks.div_ceil(8) {
        return RpcResult::Success(PirReadResult::Inval.serialize_alloc());
    }
    match state.pir_read(&args.query) {
        Ok(block) => {
            if state.verbose {
                eprintln!("received {}", bits(&args.query, state.blocks));
                eprintln!("returned {}", hex(&block));
            }
            RpcResult::Success(PirReadResult::Ok(PirReadResOk { block }).serialize_alloc())
        }
        Err(_) => RpcResult::SystemErr,
    }
}

fn main() -> io::Result<()> {
    let cli = Cli::parse();

    let mut state = State {
        entries: Vec::new(),
        block_size: cli.block_size,
        blocks: cli.blocks,
        used: 0,
        verbose: cli.verbose,
    };
    state.add_dir(&cli.dir, cli.slack)?;
    assert!(
        state.used <= state.blocks,
        "the export needs {} blocks, but --blocks is {}",
        state.used,
        state.blocks
    );
    eprintln!(
        "{}: {} entries using {} of {} blocks",
        cli.listen,
        state.entries.len(),
        state.used,
        state.blocks
    );

    let mut procedures: Vec<Option<RpcProcedure<State>>> = vec![None; 23];
    procedures[NFS_V3::GETATTR as usize] = Some(getattr);
    procedures[NFS_V3::LOOKUP as usize] = Some(lookup);
    procedures[NFS_V3::READ as usize] = Some(read);
    procedures[NFS_V3::WRITE as usize] = Some(write);
    procedures[NFS_V3::READDIR as usize] = Some(readdir);
    procedures[NFS_V3::PIR_READ as usize] = Some(pir_read);

    let mut program = RpcProgram::new(
        NFS_PROGRAM,
        NFS_V3::VERSION,
        NFS_V3::VERSION,
        procedures,
        state,
    );

    // Calls are handled strictly one at a time, which is what keeps the two replicas consistent
    // (given a single client that waits for both replicas to finish each write).
    run_blocking_tcp_server(&mut program, TcpListener::bind(&cli.listen)?);
    Ok(())
}
