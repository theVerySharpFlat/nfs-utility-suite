use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Instant;

use clap::{Parser, Subcommand};
use nfs3::nfs3_xdr::FileType;
use pir_client::{Client, Padding, Result};

mod fuse;

/// The most bytes to read or write in one call.
const CHUNK: usize = 1 << 20;

#[derive(Parser)]
struct Cli {
    /// The addresses of the two replicas.
    #[arg(long, num_args = 2, default_values = ["127.0.0.1:2049", "127.0.0.1:2050"])]
    servers: Vec<String>,

    #[arg(long, default_value_t = 4096)]
    block_size: u64,

    /// Total number of blocks in the PIR database. Must match the servers.
    #[arg(long)]
    blocks: u64,

    /// Read with ordinary READ calls to the first replica instead of with PIR.
    #[arg(long)]
    no_pir: bool,

    /// Print every PIR query and the answers to it.
    #[arg(long)]
    verbose: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List a directory.
    Ls { path: PathBuf },
    /// Copy a file to standard output.
    Read { path: PathBuf },
    /// Download files into a directory, hiding their sizes behind a padded number of queries.
    Fetch {
        paths: Vec<PathBuf>,
        #[arg(long)]
        output: PathBuf,
        /// none, pow2, padme, or a number to pad to a multiple of.
        #[arg(long, default_value = "none")]
        pad: Padding,
    },
    /// Overwrite part of a file with standard input.
    Write {
        path: PathBuf,
        #[arg(long, default_value_t = 0)]
        offset: u64,
    },
    /// Mount the export as a FUSE filesystem.
    Mount { mountpoint: PathBuf },
    /// Time reads of a file, and count the bytes that they put on the network.
    Bench {
        path: PathBuf,
        /// How many reads to do.
        #[arg(long, default_value_t = 100)]
        reads: u64,
        /// Bytes per read. Defaults to one block.
        #[arg(long)]
        size: Option<u32>,
        /// Read at random offsets instead of going through the file in order.
        #[arg(long)]
        random: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let servers = [cli.servers[0].as_str(), cli.servers[1].as_str()];
    let mut client = Client::connect(servers, cli.block_size, cli.blocks, !cli.no_pir)?;
    client.verbose = cli.verbose;

    match cli.command {
        Command::Ls { path } => {
            // The listing comes out of the index, so the replicas do not see which directory
            // it is for.
            client.resolve(&path)?;
            let dir = path.strip_prefix("/").unwrap_or(&path);
            let mut entries: Vec<_> = client
                .index
                .iter()
                .filter(|(path, _)| path.parent() == Some(dir))
                .collect();
            entries.sort_by_key(|(path, _)| *path);
            for (path, (_, attrs)) in entries {
                let slash = if attrs.r#type == FileType::Dir {
                    "/"
                } else {
                    ""
                };
                let name = path.file_name().unwrap().display();
                println!("{:>12} {name}{slash}", attrs.size);
            }
        }
        Command::Read { path } => {
            let (file, attrs) = client.resolve(&path)?;
            for offset in (0..attrs.size).step_by(CHUNK) {
                let count = (attrs.size - offset).min(CHUNK as u64) as u32;
                std::io::stdout().write_all(&client.read(&file, offset, count)?)?;
            }
        }
        Command::Fetch { paths, output, pad } => {
            let files = client.fetch(&paths, pad)?;
            let real: u64 = files
                .iter()
                .map(|data| (data.len() as u64).div_ceil(cli.block_size))
                .sum();
            for (path, data) in paths.iter().zip(files) {
                std::fs::write(output.join(path.file_name().ok_or("not a file")?), data)?;
            }
            eprintln!("{real} blocks fetched with {} queries", client.queries);
        }
        Command::Write { path, offset } => {
            let (file, _) = client.resolve(&path)?;
            let mut data = Vec::new();
            std::io::stdin().read_to_end(&mut data)?;
            for (i, chunk) in data.chunks(CHUNK).enumerate() {
                client.write(&file, offset + (i * CHUNK) as u64, chunk)?;
            }
        }
        Command::Mount { mountpoint } => {
            let mut config = fuser::Config::default();
            config
                .mount_options
                .push(fuser::MountOption::FSName("pir".into()));
            fuser::mount(fuse::Fs::new(client)?, mountpoint, &config)?;
        }
        Command::Bench {
            path,
            reads,
            size,
            random,
        } => {
            let size = size.unwrap_or(cli.block_size as u32);
            let (file, attrs) = client.resolve(&path)?;
            // The reads are at multiples of `size`, wrapping around at the end of the file.
            let positions = attrs.size / size as u64;
            if positions == 0 {
                return Err("the file is smaller than one read".into());
            }

            let before = client.traffic();
            let start = Instant::now();
            for i in 0..reads {
                let mut position = i.to_le_bytes();
                if random {
                    getrandom::fill(&mut position)?;
                }
                let offset = u64::from_le_bytes(position) % positions * size as u64;
                client.read(&file, offset, size)?;
            }
            let seconds = start.elapsed().as_secs_f64();
            let after = client.traffic();

            println!(
                "pir={} random={random} reads={reads} size={size} ms_per_read={:.3} \
                 sent_per_read={} received_per_read={}",
                !cli.no_pir,
                seconds * 1000.0 / reads as f64,
                (after.0 - before.0) / reads,
                (after.1 - before.1) / reads,
            );
        }
    }
    Ok(())
}
