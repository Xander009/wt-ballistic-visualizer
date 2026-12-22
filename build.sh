#!/bin/sh
# Linux: builds the app. ./build.sh run = run it from ../data, lite / max / both = the self-contained programs in dist/.
set -e
cd "$(dirname "$0")/rust"
case "$1" in
run) exec cargo run --release --bin wtv ;;
lite | max | both) ;;
*) echo "usage: ./build.sh run|lite|max|both"; exit 2 ;;
esac
cargo build --release
[ "$1" = max ] || ./target/release/bundle
[ "$1" = lite ] || ./target/release/bundle --max
echo "Done: the programs are in dist/"
