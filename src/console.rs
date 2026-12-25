//! What is printed on the console, by a thread of its own: Windows holds up whoever writes to a
//! console window while text in it is selected, which one click does. Recording must not wait.

use std::{
    io::{self, Write},
    sync::{
        OnceLock,
        mpsc::{Sender, SyncSender, channel, sync_channel},
    },
    thread,
    time::Duration,
};

/// Lines that wait while the console is held up. More are not printed; the GUI has them.
const WAITING: usize = 1000;

enum Item {
    Out(String),
    Err(Vec<u8>),
    /// Everything before this has been printed.
    Done(Sender<()>),
}

fn print(item: Item) -> bool {
    static PRINTER: OnceLock<SyncSender<Item>> = OnceLock::new();
    let tx = PRINTER.get_or_init(|| {
        let (tx, rx) = sync_channel(WAITING);
        thread::spawn(move || {
            for item in rx {
                // Not println!, which panics when the console is gone.
                match item {
                    Item::Out(text) => drop(writeln!(io::stdout(), "{text}")),
                    Item::Err(bytes) => drop(io::stderr().write_all(&bytes)),
                    Item::Done(tx) => drop(tx.send(())),
                }
            }
        });
        tx
    });
    tx.try_send(item).is_ok()
}

/// Prints a line, without waiting for the console.
pub fn line(text: impl Into<String>) {
    print(Item::Out(text.into()));
}

/// Waits until everything is printed, but no longer than `wait`.
pub fn flush(wait: Duration) {
    let (tx, rx) = channel();
    if print(Item::Done(tx)) {
        rx.recv_timeout(wait).ok();
    }
}

/// Standard error, without waiting for the console.
pub struct Stderr;

impl Write for Stderr {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        print(Item::Err(buf.to_vec()));
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
