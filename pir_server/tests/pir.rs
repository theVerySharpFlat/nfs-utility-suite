//! End-to-end tests: each one starts two real replicas on copies of a directory, and talks to
//! them with the client library.

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use pir_client::{padded, Client, Padding};

const BLOCK_SIZE: u64 = 512;
const BLOCKS: u64 = 1024;

/// Two running replicas, which are stopped when this is dropped.
struct Replicas {
    dir: PathBuf,
    addresses: [String; 2],
    servers: Vec<Child>,
}

impl Replicas {
    fn start(test: &str, files: &[(&str, Vec<u8>)], slack: u64) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);
        let _ = fs::remove_dir_all(&dir);

        let mut addresses = Vec::new();
        let mut servers = Vec::new();
        for replica in ["a", "b"] {
            for (path, data) in files {
                let path = dir.join(replica).join(path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, data).unwrap();
            }

            // Ask the OS for a port that is free, and then let go of it for the server to use.
            let address = TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap();
            addresses.push(address.to_string());
            servers.push(
                Command::new(env!("CARGO_BIN_EXE_pir_server"))
                    .arg(dir.join(replica))
                    .args(["--listen", &address.to_string()])
                    .args(["--block-size", &BLOCK_SIZE.to_string()])
                    .args(["--blocks", &BLOCKS.to_string()])
                    .args(["--slack", &slack.to_string()])
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap(),
            );
        }
        Self {
            dir,
            addresses: addresses.try_into().unwrap(),
            servers,
        }
    }

    /// Connects once both replicas have started listening.
    fn client(&self, blocks: u64) -> Client {
        let addresses = [self.addresses[0].as_str(), self.addresses[1].as_str()];
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match Client::connect(addresses, BLOCK_SIZE, blocks, true) {
                Ok(client) => return client,
                Err(error) if Instant::now() > deadline => panic!("cannot connect: {error}"),
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }

    /// What a file holds on disk on each of the replicas.
    fn on_disk(&self, path: &str) -> [Vec<u8>; 2] {
        ["a", "b"].map(|replica| fs::read(self.dir.join(replica).join(path)).unwrap())
    }
}

impl Drop for Replicas {
    fn drop(&mut self) {
        for server in &mut self.servers {
            let _ = server.kill();
            let _ = server.wait();
        }
    }
}

/// Some bytes that are different for each `seed`.
fn bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i.wrapping_mul(2654435761) >> 7) as u8 ^ seed)
        .collect()
}

#[test]
fn reads_return_the_contents_of_the_files() {
    let block = BLOCK_SIZE as usize;
    let files = [
        ("empty", bytes(0, 1)),
        ("one_byte", bytes(1, 2)),
        ("almost_a_block", bytes(block - 1, 3)),
        ("a_block", bytes(block, 4)),
        ("over_a_block", bytes(block + 1, 5)),
        // More blocks than the server reads from a file at a time.
        ("dir/sub/large", bytes(300 * block + 7, 6)),
    ];
    let replicas = Replicas::start("reads", &files, 0);
    let mut client = replicas.client(BLOCKS);

    for pir in [true, false] {
        client.pir = pir;
        for (path, data) in &files {
            let (file, attrs) = client.resolve(Path::new(path)).unwrap();
            assert_eq!(attrs.size, data.len() as u64, "{path}");
            assert_eq!(
                &client.read(&file, 0, data.len() as u32).unwrap(),
                data,
                "{path}"
            );
        }

        // A read that starts and ends in the middle of a block.
        let (file, _) = client.resolve(Path::new("dir/sub/large")).unwrap();
        assert_eq!(
            client.read(&file, 700, 1000).unwrap(),
            files[5].1[700..1700]
        );
    }
}

#[test]
fn directories_can_be_listed() {
    let files = [
        ("b", bytes(10, 1)),
        ("a/c", bytes(10, 2)),
        ("a/d/e", bytes(10, 3)),
    ];
    let replicas = Replicas::start("listing", &files, 0);
    let mut client = replicas.client(BLOCKS);

    let mut names = |path: &str| -> Vec<String> {
        let (dir, _) = client.resolve(Path::new(path)).unwrap();
        let entries = client.readdir(&dir).unwrap();
        entries
            .iter()
            .map(|entry| entry.name.to_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(names("/"), ["a", "b"]);
    assert_eq!(names("a"), ["c", "d"]);
    assert_eq!(names("a/d"), ["e"]);

    assert!(client.resolve(Path::new("a/missing")).is_err());
    assert!(client.resolve(Path::new("a/..")).is_err());
}

#[test]
fn writes_reach_both_replicas() {
    let files = [("first", bytes(1000, 1)), ("second", bytes(1000, 2))];
    // "first" has 2 blocks of data and 2 of slack, so it can hold 2048 bytes.
    let replicas = Replicas::start("writes", &files, 2);
    let mut client = replicas.client(BLOCKS);
    let (first, _) = client.resolve(Path::new("first")).unwrap();

    // Overwrite the middle of the file, and then grow it into its slack.
    let mut expected = files[0].1.clone();
    expected[300..900].copy_from_slice(&bytes(600, 7));
    expected.extend(bytes(100, 8));
    client.write(&first, 300, &bytes(600, 7)).unwrap();
    client.write(&first, 1000, &bytes(100, 8)).unwrap();

    assert_eq!(client.getattr(&first).unwrap().size, 1100);
    assert_eq!(client.read(&first, 0, 1100).unwrap(), expected);
    assert_eq!(replicas.on_disk("first"), [expected.clone(), expected]);

    // The file cannot grow past its slack, into the blocks of the next file.
    assert!(client.write(&first, 2048, &[0]).is_err());
    let (second, _) = client.resolve(Path::new("second")).unwrap();
    assert_eq!(client.read(&second, 0, 1000).unwrap(), files[1].1);
}

#[test]
fn a_query_of_the_wrong_size_is_rejected() {
    let files = [("file", bytes(100, 1))];
    let replicas = Replicas::start("wrong_size", &files, 0);

    let mut client = replicas.client(BLOCKS + 8);
    let (file, _) = client.resolve(Path::new("file")).unwrap();
    assert!(client.read(&file, 0, 100).is_err());
}

#[test]
fn a_fetch_sends_the_padded_number_of_queries() {
    let block = BLOCK_SIZE as usize;
    // 3 blocks and 6 blocks.
    let files = [
        ("x", bytes(2 * block + 1, 1)),
        ("dir/y", bytes(6 * block, 2)),
    ];
    let replicas = Replicas::start("fetch", &files, 0);
    let mut client = replicas.client(BLOCKS);

    let policies = [
        (Padding::None, 9),
        (Padding::PowerOfTwo, 16),
        (Padding::Multiple(5), 10),
        (Padding::Padme, 10),
    ];
    for (padding, queries) in policies {
        let before = client.queries;
        let fetched = client
            .fetch(&["x".into(), "dir/y".into()], padding)
            .unwrap();
        assert_eq!(fetched, [files[0].1.clone(), files[1].1.clone()]);
        assert_eq!(client.queries - before, queries, "{padding:?}");
        assert_eq!(padded(9, padding), queries);
    }
}
