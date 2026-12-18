use std::process::ExitCode;

const BUILD_ID: &str = concat!("ark-server-hub-build-id=", env!("HUB_GIT_HASH"), ";");

fn main() -> ExitCode {
    std::hint::black_box(BUILD_ID);
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() == 1 && args[0] == "--version" {
        println!(
            "{} {} ({} {})",
            env!("CARGO_BIN_NAME"),
            env!("CARGO_PKG_VERSION"),
            env!("HUB_GIT_HASH"),
            env!("HUB_BUILD_TARGET")
        );
        return ExitCode::SUCCESS;
    }
    ExitCode::from(ark_server_hub::daemon::run(args))
}
