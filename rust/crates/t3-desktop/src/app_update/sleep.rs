//! When this computer wakes up (Electron's `resume`, which reads the same signal on Linux).

use futures_util::StreamExt as _;
use tokio::sync::mpsc;

/// Closes when nothing on this computer tells.
pub fn resumes() -> mpsc::UnboundedReceiver<()> {
    let (woke, receiver) = mpsc::unbounded_channel();
    drop(crate::bridge::spawn(async move {
        if let Err(error) = follow(&woke).await {
            eprintln!("cannot hear when this computer wakes up: {error}");
        }
    }));
    receiver
}

#[cfg(target_os = "linux")]
async fn follow(woke: &mpsc::UnboundedSender<()>) -> zbus::Result<()> {
    let bus = zbus::Connection::system().await?;
    let logind = zbus::Proxy::new(
        &bus,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    );
    let mut signals = logind.await?.receive_signal("PrepareForSleep").await?;
    while let Some(signal) = signals.next().await {
        let is_going: bool = signal.body().deserialize()?;
        if !is_going && woke.send(()).is_err() {
            break;
        }
    }
    Ok(())
}
