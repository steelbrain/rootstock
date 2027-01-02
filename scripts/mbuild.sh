set -e; f=crates/state/src/plan.rs; cp $f /tmp/plan.rs; mkdir -p target/keep
for v in "now:0, 1, 2, 19, 20, 21, 30, 31" "go:0, 1, 2, 3, 4, 5, 30, 31" "clang:0, 1, 8, 9, 19, 20, 30, 31"; do sed "s/^const LINUX: .*/const LINUX: [u8; 8] = [${v#*:}];/" /tmp/plan.rs > $f
CARGO_TARGET_DIR=$PWD/target/speed cargo build -q --locked --profile=dist -p monitor --target x86_64-unknown-none; cp target/speed/x86_64-unknown-none/dist/monitor target/keep/m-${v%%:*}; done; cp /tmp/plan.rs $f
cargo xtask speed --whole /dev/null /tmp nobody > /dev/null 2>&1 || true; for t in x86_64-unknown-linux-gnu aarch64-unknown-none x86_64-unknown-none; do cp target/speed/$t/dist/speed target/keep/s-$t; done; ls -la target/keep
