default:
    @just --list

check:
    cargo fmt --all --check
    cargo clippy --workspace --all-targets --all-features -- -D warnings
    cargo test --workspace

run *ARGS:
    cargo run -- {{ARGS}}

test:
    cargo test --workspace

fmt:
    cargo fmt --all

build:
    cargo build --workspace --release

deny:
    cargo deny check

mail-deps:
    cargo tree -p postblox-mail --edges normal > /tmp/postblox-mail-tree.txt
    if grep -E '\b(tokio|sqlx|reqwest|ratatui|lettre) v' /tmp/postblox-mail-tree.txt; then cat /tmp/postblox-mail-tree.txt; exit 1; fi

# The mail program with invented mail. Your own accounts are not touched.
demo *ARGS:
    cargo run --quiet --features demo --example demo -- {{ARGS}}

# Times of the requests that a person or an agent waits for.
bench:
    cargo bench --features demo --bench daemon
    cargo bench -p postblox-mail

# The daemon against a real mail server. Needs podman or docker.
test-mail-server *ARGS:
    tests/mail_server/run.sh {{ARGS}}
