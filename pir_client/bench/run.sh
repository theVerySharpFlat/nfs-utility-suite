#!/usr/bin/env bash
# Measures PIR reads against direct reads, and writes the results as CSV to standard output.
#
# usage: run.sh <scratch directory>     (it should be on a tmpfs, or fit in the page cache)
#
# Both replicas export the same directory, which is fine because nothing is written.
set -euo pipefail

scratch=$1
bin=$(cd "$(dirname "$0")/../.." && pwd)/target/release
cargo build --release -p pir_server -p pir_client >&2

# run <database MiB> <block size> <PIR reads per run>
run() {
    local mib=$1 block_size=$2 pir_reads=$3
    local blocks=$((mib * 1024 * 1024 / block_size))
    local common=(--block-size "$block_size" --blocks "$blocks")

    "$bin/pir_server" "$scratch/$mib" --listen 127.0.0.1:20491 "${common[@]}" 2>/dev/null &
    local first=$!
    "$bin/pir_server" "$scratch/$mib" --listen 127.0.0.1:20492 "${common[@]}" 2>/dev/null &
    local second=$!
    sleep 0.5

    for repetition in 1 2 3; do
        for mode in pir direct; do
            for pattern in sequential random; do
                local args=(--servers 127.0.0.1:20491 127.0.0.1:20492 "${common[@]}")
                local reads=$pir_reads
                if [ $mode = direct ]; then args+=(--no-pir); reads=2000; fi
                if [ $pattern = random ]; then random=--random; else random=; fi

                "$bin/pir_client" "${args[@]}" bench data.bin --reads "$reads" $random |
                    sed -E "s/.*ms_per_read=([^ ]+) sent_per_read=([^ ]+) received_per_read=([^ ]+)/$mib,$block_size,$mode,$pattern,$repetition,\1,\2,\3/"
            done
        done
    done
    kill $first $second
    wait $first $second 2>/dev/null || true
}

echo "database_mib,block_size,mode,pattern,repetition,ms_per_read,sent_per_read,received_per_read"
for mib in 64 256 1024 2048; do
    mkdir -p "$scratch/$mib"
    head -c $((mib * 1024 * 1024)) /dev/urandom >"$scratch/$mib/data.bin"

    run $mib 4096 $((6400 / mib + 10))
    if [ $mib = 1024 ]; then
        run $mib 16384 15
        run $mib 65536 15
    fi
    rm -r "$scratch/$mib"
done
