//! Client for the two-replica PIR file server.
//!
//! On connecting, the client lists the whole export from the first replica, as every client
//! does, and after that resolves paths without the network. Writes go to both replicas in the
//! clear. Reads are private: each block is fetched with the two-server PIR scheme of Chor et al.,
//! so neither replica learns which block was read. What a replica can still see is how many
//! blocks are read, which `Padding` hides in part.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::thread;

use nfs3::nfs3_xdr::{procedures::*, *};
use rpc_blocking::client::do_rpc_call;
use rpc_protocol::{CallBody, OpaqueAuth, RPC_VERSION};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub struct Client {
    servers: [Server; 2],
    block_size: u64,
    /// Total number of blocks in the PIR database.
    blocks: u64,
    /// If false, reads are ordinary READ calls to the first replica (the baseline).
    pub pir: bool,
    /// If true, every PIR query and the answers to it are printed.
    pub verbose: bool,
    pub index: HashMap<PathBuf, (FileHandle, FileAttributes)>,
    /// How many PIR queries have been sent to each replica so far.
    pub queries: u64,
}

/// How `Client::fetch` rounds up the number of queries that it sends.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Padding {
    None,
    PowerOfTwo,
    /// Round up to a multiple of this.
    Multiple(u64),
    /// Padmé, from "Reducing Metadata Leakage from Encrypted Files and Communication with PURBs"
    /// (Nikitin et al., 2019).
    Padme,
}

impl FromStr for Padding {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, String> {
        match (s, s.parse()) {
            ("none", _) => Ok(Self::None),
            ("pow2", _) => Ok(Self::PowerOfTwo),
            ("padme", _) => Ok(Self::Padme),
            (_, Ok(multiple)) if multiple > 0 => Ok(Self::Multiple(multiple)),
            _ => Err("expected none, pow2, padme or a positive number".into()),
        }
    }
}

/// The number of queries to send when `count` of them are needed.
pub fn padded(count: u64, padding: Padding) -> u64 {
    match padding {
        Padding::None => count,
        Padding::PowerOfTwo => count.next_power_of_two(),
        Padding::Multiple(multiple) => count.next_multiple_of(multiple),
        Padding::Padme if count < 2 => count,
        Padding::Padme => {
            // `count` is a one followed by `length` more bits. Keep as many of those as it takes
            // to write `length` itself, and round up so that the rest of them are zero.
            let length = count.ilog2();
            let kept = length.ilog2() + 1;
            count.next_multiple_of(1 << (length - kept))
        }
    }
}

/// A connection to one replica, which counts the bytes that cross it.
struct Server {
    stream: TcpStream,
    sent: u64,
    received: u64,
}

impl Read for Server {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = self.stream.read(buf)?;
        self.received += len as u64;
        Ok(len)
    }
}

impl Write for Server {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let len = self.stream.write(buf)?;
        self.sent += len as u64;
        Ok(len)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// The handle of the export's root directory, which is known ahead of time instead of being
/// obtained from a mount service.
pub fn root() -> FileHandle {
    FileHandle { data: vec![0; 16] }
}

fn call(server: &mut Server, proc: u32, arg: &[u8]) -> Result<Vec<u8>> {
    let body = CallBody {
        rpcvers: RPC_VERSION,
        prog: NFS_PROGRAM,
        vers: NFS_V3::VERSION,
        proc,
        cred: OpaqueAuth::none(),
        verf: OpaqueAuth::none(),
    };
    Ok(do_rpc_call(server, body, arg)?)
}

/// Does a call and decodes its result, returning early with an error unless the status is Ok.
macro_rules! call {
    ($server:expr, $proc:ident, $result:ident, $args:expr) => {
        match $result::deserialize(&call($server, NFS_V3::$proc, &$args.serialize_alloc())?)?.0 {
            $result::Ok(ok) => ok,
            error => return Err(format!("{}: {error:?}", stringify!($proc)).into()),
        }
    };
}

fn pir_call(server: &mut Server, query: Vec<u8>) -> Result<Vec<u8>> {
    Ok(call!(server, PIR_READ, PirReadResult, PirReadArgs { query }).block)
}

/// Makes the two queries that fetch block `index` out of `blocks`: a uniformly random bit vector,
/// and the same vector with bit `index` flipped. Either one alone says nothing about `index`.
fn queries(blocks: u64, index: u64) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut query = vec![0; blocks.div_ceil(8) as usize];
    getrandom::fill(&mut query)?;
    let mut flipped = query.clone();
    flipped[(index / 8) as usize] ^= 1 << (index % 8);
    Ok((query, flipped))
}

/// A query as one character per block, for `Client::verbose`.
fn bits(query: &[u8], blocks: u64) -> String {
    (0..blocks)
        .map(|i| char::from(b'0' + (query[(i / 8) as usize] >> (i % 8) & 1)))
        .collect()
}

fn hex(block: &[u8]) -> String {
    block.iter().map(|byte| format!("{byte:02x} ")).collect()
}

impl Client {
    pub fn connect(addresses: [&str; 2], block_size: u64, blocks: u64, pir: bool) -> Result<Self> {
        let connect = |address| -> Result<Server> {
            let stream = TcpStream::connect(address)?;
            stream.set_nodelay(true)?;
            Ok(Server {
                stream,
                sent: 0,
                received: 0,
            })
        };
        let mut client = Self {
            servers: [connect(addresses[0])?, connect(addresses[1])?],
            block_size,
            blocks,
            pir,
            verbose: false,
            index: HashMap::new(),
            queries: 0,
        };

        let mut index = HashMap::new();
        client.walk(&root(), Path::new(""), &mut index)?;
        let root_attrs = client.getattr(&root())?;
        index.insert(Path::new("").to_path_buf(), (root(), root_attrs));
        client.index = index;

        Ok(client)
    }

    /// The total number of bytes sent to and received from the replicas so far.
    pub fn traffic(&self) -> (u64, u64) {
        let [first, second] = &self.servers;
        (first.sent + second.sent, first.received + second.received)
    }

    pub fn getattr(&mut self, object: &FileHandle) -> Result<FileAttributes> {
        let args = GetAttrArgs {
            object: object.clone(),
        };
        Ok(call!(&mut self.servers[0], GETATTR, GetAttrResult, args).obj_attributes)
    }

    pub fn lookup(
        &mut self,
        dir: &FileHandle,
        name: &OsStr,
    ) -> Result<(FileHandle, FileAttributes)> {
        let args = LookupArgs {
            what: DiropArgs {
                dir: dir.clone(),
                name: name.to_owned(),
            },
        };
        let ok = call!(&mut self.servers[0], LOOKUP, LookupResult, args);
        Ok((
            ok.object,
            ok.obj_attributes.inner.ok_or("LOOKUP: no attributes")?,
        ))
    }

    fn walk(
        &mut self,
        dir: &FileHandle,
        base: &Path,
        found: &mut HashMap<PathBuf, (FileHandle, FileAttributes)>,
    ) -> Result<()> {
        for entry in self.readdir(dir)? {
            let (handle, attrs) = self.lookup(dir, &entry.name)?;
            let path = base.join(&entry.name);
            if attrs.r#type == FileType::Dir {
                self.walk(&handle, &path, found)?;
            }
            found.insert(path, (handle, attrs));
        }
        Ok(())
    }

    /// Looks up a path relative to the root of the export.
    pub fn resolve(&mut self, path: &Path) -> Result<(FileHandle, FileAttributes)> {
        self.index
            .get(path.strip_prefix("/").unwrap_or(path))
            .cloned()
            .ok_or(format!("failed to resolve path {}", path.display()).into())
    }

    pub fn readdir(&mut self, dir: &FileHandle) -> Result<Vec<Entry>> {
        let args = ReaddirArgs {
            dir: dir.clone(),
            cookie: 0,
            cookieverf: CookieVerf::default(),
            count: u32::MAX,
        };
        Ok(call!(&mut self.servers[0], READDIR, ReaddirResult, args)
            .reply
            .entries)
    }

    /// Reads `count` bytes at `offset`.
    ///
    /// A PIR read cannot tell where the file ends (asking would reveal which file is being
    /// read), so the caller must not ask for more than the file holds.
    pub fn read(&mut self, file: &FileHandle, offset: u64, count: u32) -> Result<Vec<u8>> {
        if !self.pir {
            let args = ReadArgs {
                file: file.clone(),
                offset,
                count,
            };
            return Ok(call!(&mut self.servers[0], READ, ReadResult, args).data);
        }

        // The second half of a handle is the number of the file's first block.
        let first_block = u64::from_be_bytes(file.data[8..16].try_into()?);
        let end = offset + count as u64;

        let mut data = Vec::new();
        for block in offset / self.block_size..end.div_ceil(self.block_size) {
            data.extend(self.pir_block(first_block + block)?);
        }
        let skip = (offset % self.block_size) as usize;
        Ok(data[skip..skip + count as usize].to_vec())
    }

    /// Reads whole files, and then sends dummy queries until the number of queries sent is
    /// `padded`. The replicas cannot tell a dummy from a real query or where one file ends and
    /// the next begins, so all that they learn about the sizes of the files is the padded total.
    pub fn fetch(&mut self, paths: &[PathBuf], padding: Padding) -> Result<Vec<Vec<u8>>> {
        let before = self.queries;
        let mut files = Vec::new();
        for path in paths {
            let (file, attrs) = self.resolve(path)?;
            // A read's count is 32 bits, so this fails for a file of 4 GiB or more.
            files.push(self.read(&file, 0, attrs.size.try_into()?)?);
        }

        let real = self.queries - before;
        // Every query is a uniformly random bit vector whatever block it is for, so a dummy can
        // ask for any block.
        for _ in real..padded(real, padding) {
            self.pir_block(0)?;
        }
        Ok(files)
    }

    /// Fetches one block without revealing its index to either replica.
    ///
    /// Each replica returns the XOR of the blocks that its query selects. Every block but `index`
    /// is selected by both queries or by neither, so it cancels out of the XOR of the answers.
    fn pir_block(&mut self, index: u64) -> Result<Vec<u8>> {
        if index >= self.blocks {
            return Err("block index is outside of the PIR database".into());
        }

        self.queries += 1;
        let (query, flipped) = queries(self.blocks, index)?;
        if self.verbose {
            eprintln!("block {index} of {}", self.blocks);
            eprintln!("  to server 1:   {}", bits(&query, self.blocks));
            eprintln!("  to server 2:   {}", bits(&flipped, self.blocks));
        }

        let [first, second] = &mut self.servers;
        let (first, second) = thread::scope(|scope| {
            let first = scope.spawn(|| pir_call(first, query));
            let second = pir_call(second, flipped);
            (first.join().unwrap(), second)
        });

        let (first, second) = (first?, second?);
        let block: Vec<u8> = first.iter().zip(&second).map(|(a, b)| a ^ b).collect();
        if self.verbose {
            eprintln!("  from server 1: {}", hex(&first));
            eprintln!("  from server 2: {}", hex(&second));
            eprintln!(
                "  xor:           {} {:?}",
                hex(&block),
                String::from_utf8_lossy(&block)
            );
        }
        Ok(block)
    }

    /// Writes to both replicas. Nothing else is sent until both have answered, so every read
    /// sees the replicas in the same state.
    pub fn write(&mut self, file: &FileHandle, offset: u64, data: &[u8]) -> Result<()> {
        let args = WriteArgs {
            file: file.clone(),
            offset,
            count: data.len() as u32,
            stable: StableHow::UNSTABLE,
            data: data.to_vec(),
        };
        for server in &mut self.servers {
            call!(server, WRITE, WriteResult, args);
        }

        if let Some((_, (_, attrs))) = self
            .index
            .iter_mut()
            .find(|(_, (handle, _))| handle.data == file.data)
        {
            if (attrs.size as usize) < data.len() + (offset as usize) {
                attrs.size = data.len() as u64 + offset;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_differ_only_in_the_wanted_bit() {
        for (blocks, index) in [(1, 0), (8, 7), (9, 8), (1000, 0), (1000, 517), (1000, 999)] {
            let (query, flipped) = queries(blocks, index).unwrap();
            assert_eq!(query.len() as u64, blocks.div_ceil(8));

            let mut difference: Vec<u8> = query.iter().zip(&flipped).map(|(a, b)| a ^ b).collect();
            assert_eq!(difference[(index / 8) as usize], 1 << (index % 8));
            difference[(index / 8) as usize] = 0;
            assert!(difference.iter().all(|byte| *byte == 0));
        }
    }

    #[test]
    fn padding_rounds_up() {
        let cases = [
            (Padding::None, vec![(0, 0), (37, 37)]),
            (
                Padding::PowerOfTwo,
                vec![(1, 1), (3, 4), (37, 64), (64, 64)],
            ),
            (
                Padding::Multiple(16),
                vec![(0, 0), (3, 16), (16, 16), (37, 48), (200, 208)],
            ),
            // 9 to 10 is the worst case that the paper gives.
            (
                Padding::Padme,
                vec![
                    (0, 0),
                    (1, 1),
                    (3, 3),
                    (9, 10),
                    (37, 40),
                    (200, 208),
                    (1000, 1024),
                ],
            ),
        ];
        for (padding, examples) in cases {
            for (count, expected) in examples {
                assert_eq!(padded(count, padding), expected, "{padding:?} {count}");
            }
            for count in 0..5000 {
                assert!(padded(count, padding) >= count);
                // Padding a padded count changes nothing.
                assert_eq!(
                    padded(padded(count, padding), padding),
                    padded(count, padding)
                );
            }
        }
        // Padmé never adds more than 12%.
        assert!((1..100_000).all(|count| padded(count, Padding::Padme) * 100 <= count * 112));
    }

    #[test]
    fn padding_is_parsed() {
        assert_eq!("padme".parse(), Ok(Padding::Padme));
        assert_eq!("16".parse(), Ok(Padding::Multiple(16)));
        assert!("0".parse::<Padding>().is_err());
        assert!("other".parse::<Padding>().is_err());
    }
}
