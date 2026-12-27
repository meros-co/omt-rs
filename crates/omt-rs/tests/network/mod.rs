/// Fails a test on Windows before it opens a port, unless `NETWORK_TESTS=1`
/// says that its program may listen. For tests that need mDNS, or the official
/// libomt, which listen on every interface: Windows' firewall asks about each
/// new program file that does, and cargo names every build anew.
#[track_caller]
pub fn allowed() {
    assert!(
        !cfg!(windows) || std::env::var("NETWORK_TESTS").is_ok_and(|v| v == "1"),
        "not run: this test listens on the network, and Windows' firewall would ask about this file. Run the \
         tests through a cargo runner that copies each program to one fixed path and sets NETWORK_TESTS=1 \
         (see \"Tests\" in README.md)"
    );
}
