//! What the command says on stderr.
//!
//! A thread of its own writes it: a stderr that nobody reads any more blocks whoever writes to
//! it, and that must hold up neither a restore nor an interrupt.

use std::io::{self, Write as _};
use std::sync::LazyLock;
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

use tokio::sync::oneshot;
use tokio::time::timeout;

/// How long what was said last has to be written before the command ends without it.
const FLUSH: Duration = Duration::from_secs(5);

/// A text, and who waits for it to be written.
type Said = (String, Option<oneshot::Sender<io::Result<()>>>);

/// Without the thread, the receiver is gone, and so is whatever is sent.
static VOICE: LazyLock<Sender<Said>> = LazyLock::new(|| {
    let (sender, said) = channel::<Said>();
    let _ = std::thread::Builder::new().spawn(move || {
        for (text, waits) in said {
            // Not `eprint!`, which panics on a closed stderr.
            let written = io::stderr().write_all(text.as_bytes());
            if let Some(waits) = waits {
                let _ = waits.send(written);
            }
        }
    });
    sender
});

/// Has `text` written once all before it is, and doesn't wait for that.
pub fn say(text: String) {
    let _ = VOICE.send((text, None));
}

/// Has `text` written, and waits until it is.
pub async fn shown(text: String) -> io::Result<()> {
    let (sender, written) = oneshot::channel();
    let _ = VOICE.send((text, Some(sender)));
    (written.await).unwrap_or_else(|_| Err(io::Error::other("nothing writes to stderr")))
}

/// Waits a little for all that was said.
pub async fn flush() {
    let _ = timeout(FLUSH, shown(String::new())).await;
}
