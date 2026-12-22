//! The `netwatcher` binary: hands the command line to the CLI module and exits with its code.

/// Runs the command line and exits with the code it returns.
fn main() {
    // cli::main: parses the arguments (program name excluded) and runs the command.
    std::process::exit(netwatcher::cli::main(std::env::args_os().skip(1)));
}
