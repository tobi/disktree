use std::process::Command;

pub fn cli_bin() -> Command {
    let mut cli = Command::new(env!("CARGO_BIN_EXE_disktree-cli"));
    cli.env("DISKTREE_RAW_CAPACITY_ONLY", "1");
    cli
}
