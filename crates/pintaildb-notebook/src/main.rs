//! `pintaildb-notebook`: the same as `pintaildb notebook`, for running the crate on its own (`cargo run -p pintaildb-notebook`).

fn main() {
    std::process::exit(pintaildb_notebook::main(std::env::args()));
}
