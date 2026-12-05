//! `pintail-notebook`: the same as `pintail notebook`, for running the crate on its own (`cargo run -p pintail-notebook`).

fn main() {
    std::process::exit(pintail_notebook::main(std::env::args()));
}
