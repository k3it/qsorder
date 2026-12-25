//! The program itself, with a console that takes no more text: Windows does that while text in the
//! window is selected. Here it is a pipe that nobody reads.

use std::{
    net::{TcpListener, UdpSocket},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const PACKET: &str = include_str!("udp-test-packet.xml");

/// Ends the program when the test does.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

#[test]
fn listens_to_the_logger_while_the_console_is_held_up() {
    let dir = std::env::temp_dir().join(format!("qsorder-console-{}", std::process::id()));
    let gui = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let udp = UdpSocket::bind("0.0.0.0:0").unwrap().local_addr().unwrap().port();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_qsorder"));
    cmd.arg("--config").arg(dir.join("config.json")).arg("--path").arg(dir.join("rec"));
    cmd.args(["--device", "no such input", "--station-nr", "99", "--upload-server", "http://127.0.0.1:9"]);
    cmd.args(["--gui-port", &gui.to_string(), "--port", &udp.to_string()]);
    // No browser opens in a restarted copy.
    cmd.env("QSORDER_RESTARTED", "1").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let _running = Running(cmd.spawn().unwrap());

    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(5))).build().into();
    let end = Instant::now() + Duration::from_secs(30);
    let wait = |what: &str| {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    };
    let heard = |call: &str| {
        let answer = agent.get(format!("http://127.0.0.1:{gui}/api/status")).call();
        let status = answer.ok().and_then(|mut r| r.body_mut().read_to_string().ok()).unwrap_or_default();
        status.contains(&format!("{call} 14 CW ignored: station 0"))
    };
    let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
    let send = |call: &str| tx.send_to(PACKET.replace("UT0UM", call).as_bytes(), ("127.0.0.1", udp)).unwrap();
    // Each QSO prints a line. All of them together are more than any pipe holds.
    let mut qso = 0;
    while qso < 4000 {
        // A few at a time: a computer drops packets that nobody has picked up yet.
        for _ in 0..50 {
            qso += 1;
            send(&format!("K{qso}X"));
        }
        let last = format!("K{qso}X");
        while !heard(&last) {
            wait(&last);
            send(&last); // it may have been sent before the program listened
        }
    }
    std::fs::remove_dir_all(dir).ok();
}
