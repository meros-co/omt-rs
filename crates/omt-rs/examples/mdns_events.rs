//! For a discovery that finds nothing: prints every event mDNS brings for OMT
//! within 8 seconds, so a browse that sees a source but can't resolve it is
//! distinguishable from one that never sees it at all.
//!
//!     cargo run -p omt-rs --example mdns_events

use std::time::{Duration, Instant};

use mdns_sd::{ServiceDaemon, ServiceEvent};

fn main() {
    let daemon = ServiceDaemon::new().expect("ServiceDaemon::new");
    let rx = daemon.browse("_omt._tcp.local.").expect("browse");
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut count = 0;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(remaining) {
            Ok(ev) => {
                count += 1;
                match ev {
                    ServiceEvent::ServiceFound(ty, name) => {
                        println!("  ServiceFound   {ty} {name}")
                    }
                    ServiceEvent::ServiceResolved(info) => println!(
                        "  ServiceResolved {} port={} addrs={:?}",
                        info.get_fullname(),
                        info.get_port(),
                        info.get_addresses()
                    ),
                    ServiceEvent::SearchStarted(s) => println!("  SearchStarted  {s}"),
                    ServiceEvent::SearchStopped(s) => println!("  SearchStopped  {s}"),
                    ServiceEvent::ServiceRemoved(ty, name) => {
                        println!("  ServiceRemoved {ty} {name}")
                    }
                }
            }
            Err(e) => {
                println!("  recv ended: {e}");
                break;
            }
        }
    }
    println!("total events: {count}");
    let _ = daemon.shutdown();
}
