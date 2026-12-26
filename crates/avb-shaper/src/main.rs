//! Shapes an interface's SR classes with the kernel's credit-based shaper,
//! at the rates avb-endpointd reserves (AVB Core 3.4). It runs as root, as
//! `avb-shaper@<interface>`, since only root may change an interface's
//! queues.

#[cfg(target_os = "linux")]
mod queues;
#[cfg(target_os = "linux")]
mod request;
#[cfg(target_os = "linux")]
mod service;

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    use std::process::ExitCode;

    let words: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let (interface, remove) = match words[..] {
        [interface] => (interface, false),
        ["--remove", interface] => (interface, true),
        _ => ("", false),
    };
    let nameable = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-');
    if interface.is_empty() || interface.starts_with(['-', '.']) || !interface.chars().all(nameable)
    {
        eprintln!("usage: avb-shaper [--remove] INTERFACE");
        return ExitCode::from(2);
    }
    if !queues::exists(interface) {
        eprintln!("no interface named {interface}");
        return if remove {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    let done = if remove {
        queues::Queues::new(interface.to_owned()).remove()
    } else {
        service::run(interface)
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("{interface}: {why}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("avb-shaper is for Linux, whose kernel has a credit-based shaper");
    std::process::exit(2);
}
