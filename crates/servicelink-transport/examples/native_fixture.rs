//! Linux-only disposable adapter acceptance client. No production credentials.
#![forbid(unsafe_code)]
#[cfg(not(target_os = "linux"))]
fn main() {
    std::process::exit(2)
}
#[cfg(target_os = "linux")]
fn main() {
    std::panic::set_hook(Box::new(|info| {
        if let Some(location) = info.location() {
            eprintln!("native fixture failed at {location}");
        }
    }));
    let mut args = std::env::args().skip(1);
    let case = args.next().unwrap();
    let port = args.next().unwrap().parse::<u16>().unwrap();
    assert!(args.next().is_none());
    isolated::run(case, port, Driver::start);
}
#[cfg(target_os = "linux")]
use servicelink_transport::{
    Cancel, Config, Driver, Enrollment, Error, ProtocolError, Query, Reads, Target, Update,
};
#[cfg(target_os = "linux")]
mod isolated;
