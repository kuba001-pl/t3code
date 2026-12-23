//! `t3`: the server, and the command line around it.

fn main() {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    std::process::exit(t3_server::cli::run(&args));
}
