#!/bin/sh
# A tiny PIR read that prints every value.   Usage: pir_client/demo.sh openssl
#
# demo/a and demo/b are identical copies of eight files of 8 bytes each (curl, git, nginx,
# openssl, python, rust, vim, zsh), so the database is eight blocks of 8 bytes.
cd "$(dirname "$0")"
cargo build --release

# Start the two servers. Each one logs the queries it receives and the answers it returns.
../target/release/pir_server demo/a --listen 127.0.0.1:12049 --block-size 8 --blocks 8 --verbose 2>/tmp/server1.log &
server1=$!
../target/release/pir_server demo/b --listen 127.0.0.1:12050 --block-size 8 --blocks 8 --verbose 2>/tmp/server2.log &
server2=$!
sleep 1

# Read one file privately.
../target/release/pir_client --servers 127.0.0.1:12049 127.0.0.1:12050 --block-size 8 --blocks 8 --verbose read "$1"
echo

kill $server1 $server2
echo "What server 1 saw:"
cat /tmp/server1.log
echo "What server 2 saw:"
cat /tmp/server2.log
