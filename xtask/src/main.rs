//! `Build_System` entry point: `cargo xtask <build|package|ami|qemu>`.
mod ami;
mod build;
mod cli;
mod content;
mod modules;
mod package;
mod qemu;

use std::path::PathBuf;

fn fail(cmd: &str, e: &str) -> ! {
    eprintln!("xtask: {cmd}: {e}");
    std::process::exit(1);
}

fn main() {
    let mut args = std::env::args().skip(1);
    let cmd = args.next();
    match cmd.as_deref() {
        Some("build") => match build::build(args.collect()) {
            Ok(out) => println!("wrote {}", out.display()),
            Err(e) => fail("build", &e),
        },
        Some("package") => {
            let efi = args.next().map_or_else(
                || cli::workspace_root().join(build::DEFAULT_EFI),
                PathBuf::from,
            );
            let out = args.next().map_or_else(
                || cli::workspace_root().join("target/quack/quack.img"),
                PathBuf::from,
            );
            match package::package(&efi, &out) {
                Ok(n) => println!("wrote {} ({n} bytes)", out.display()),
                Err(e) => fail("package", &e),
            }
        }
        Some("ami") => {
            if let Err(e) = ami::ami(args.collect()) {
                fail("ami", &e);
            }
        }
        Some("qemu") => {
            if let Err(e) = qemu::qemu(args.collect()) {
                fail("qemu", &e);
            }
        }
        _ => {
            eprintln!("usage: cargo xtask <build|package|ami|qemu>");
            std::process::exit(2);
        }
    }
}
