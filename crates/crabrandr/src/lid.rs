//! The logind implementation of [`LidSource`] (R-PROF-3).
//!
//! logind exposes `LidClosed` on `org.freedesktop.login1.Manager` and emits
//! `PropertiesChanged` when it flips, so lid changes arrive without polling. logind has no
//! property for "this machine has a lid" (`LidClosed` is simply false on a desktop), so
//! presence is taken from the kernel's ACPI lid button directory
//! ([`ACPI_LID_DIR`]). A laptop that exposes its lid another way (for example a lid switch
//! that is not registered with ACPI) has no entry there and is treated as having no lid.

use std::path::Path;

use crabrandr_core::lid::{LidError, LidReading, LidSource, LidState};
use futures_lite::StreamExt;
use zbus::{
    Connection, Proxy,
    proxy::{CacheProperties, PropertyStream},
};

const DESTINATION: &str = "org.freedesktop.login1";
const PATH: &str = "/org/freedesktop/login1";
const INTERFACE: &str = "org.freedesktop.login1.Manager";
const LID_CLOSED: &str = "LidClosed";

/// Where the kernel lists lid switches on ACPI machines: one subdirectory per lid.
pub const ACPI_LID_DIR: &str = "/proc/acpi/button/lid";

/// Whether `dir` lists at least one lid switch. A missing or unreadable directory means no
/// lid.
pub fn has_lid_switch(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some())
}

/// Maps what is known about the machine to a reading.
///
/// `lid_closed` is logind's `LidClosed`; it is ignored when the machine has no lid.
pub fn reading_from_logind(has_lid: bool, lid_closed: bool) -> LidReading {
    match (has_lid, lid_closed) {
        (false, _) => LidReading::NoLid,
        (true, true) => LidReading::Lid(LidState::Closed),
        (true, false) => LidReading::Lid(LidState::Open),
    }
}

fn unavailable(error: zbus::Error) -> LidError {
    LidError::Unavailable(error.to_string())
}

/// Lid state from logind on the system bus.
///
/// All calls block the calling thread; none of them poll.
pub struct LogindLidSource {
    /// Reads without a cache: before systemd 256 logind announces no change of
    /// `LidClosed`, so a cached value would stay what it first was.
    proxy: Proxy<'static>,
    changes: PropertyStream<'static, bool>,
    has_lid: bool,
    last: LidReading,
}

impl LogindLidSource {
    /// Connects to the system bus and starts listening for lid changes.
    ///
    /// On a machine without a lid the source reports [`LidReading::NoLid`] and never
    /// delivers a change.
    pub fn connect() -> Result<Self, LidError> {
        Self::connect_with(has_lid_switch(Path::new(ACPI_LID_DIR)))
    }

    fn connect_with(has_lid: bool) -> Result<Self, LidError> {
        zbus::block_on(async {
            let connection = Connection::system().await.map_err(unavailable)?;
            Self::on(&connection, has_lid).await
        })
    }

    async fn on(connection: &Connection, has_lid: bool) -> Result<Self, LidError> {
        // Changes are only delivered by a proxy that caches.
        let cached = Proxy::new(connection, DESTINATION, PATH, INTERFACE)
            .await
            .map_err(unavailable)?;
        let changes = cached.receive_property_changed(LID_CLOSED).await;
        let proxy: Proxy<'static> = zbus::proxy::Builder::new(connection)
            .destination(DESTINATION)
            .path(PATH)
            .interface(INTERFACE)
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(unavailable)?;
        let closed: bool = proxy.get_property(LID_CLOSED).await.map_err(unavailable)?;
        Ok(Self {
            proxy,
            changes,
            has_lid,
            last: reading_from_logind(has_lid, closed),
        })
    }
}

impl LidSource for LogindLidSource {
    fn current(&self) -> Result<LidReading, LidError> {
        if !self.has_lid {
            return Ok(LidReading::NoLid);
        }
        let closed: bool =
            zbus::block_on(self.proxy.get_property(LID_CLOSED)).map_err(unavailable)?;
        Ok(reading_from_logind(true, closed))
    }

    fn wait_for_change(&mut self) -> Result<LidReading, LidError> {
        if !self.has_lid {
            // Nothing can change; the daemon must not wait on a lid that is not there.
            return Err(LidError::Stopped);
        }
        loop {
            let Some(change) = zbus::block_on(self.changes.next()) else {
                return Err(LidError::Stopped);
            };
            let closed: bool = zbus::block_on(change.get()).map_err(unavailable)?;
            let reading = reading_from_logind(true, closed);
            if reading != self.last {
                self.last = reading;
                return Ok(reading);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        os::unix::net::UnixStream,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering::SeqCst},
        },
    };

    use super::*;

    /// logind's `LidClosed`, on a private peer-to-peer connection.
    struct Logind(Arc<AtomicBool>);

    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl Logind {
        #[zbus(property)]
        fn lid_closed(&self) -> bool {
            self.0.load(SeqCst)
        }
    }

    /// A source on a fake logind, with that logind's lid and the server's connection.
    fn fake_logind() -> (LogindLidSource, Arc<AtomicBool>, Connection) {
        let closed = Arc::new(AtomicBool::new(false));
        let (ours, theirs) = UnixStream::pair().unwrap();
        let server = zbus::connection::Builder::unix_stream(theirs)
            .server(zbus::Guid::generate())
            .p2p()
            .serve_at(PATH, Logind(closed.clone()));
        let client = zbus::connection::Builder::unix_stream(ours).p2p();
        zbus::block_on(async {
            let (server, client) = futures_lite::future::try_zip(server.build(), client.build())
                .await
                .unwrap();
            let source = LogindLidSource::on(&client, true).await.unwrap();
            (source, closed, server)
        })
    }

    #[test]
    fn a_change_logind_does_not_announce_is_still_read() {
        let (source, closed, _server) = fake_logind();
        assert_eq!(source.current(), Ok(LidReading::Lid(LidState::Open)));
        closed.store(true, SeqCst);
        assert_eq!(source.current(), Ok(LidReading::Lid(LidState::Closed)));
    }

    #[test]
    fn a_change_logind_announces_is_delivered() {
        let (mut source, closed, server) = fake_logind();
        let (sender, changed) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(source.wait_for_change()));
        closed.store(true, SeqCst);
        zbus::block_on(async {
            let logind = server.object_server().interface::<_, Logind>(PATH).await?;
            let emitter = logind.signal_emitter();
            logind.get().await.lid_closed_changed(emitter).await
        })
        .unwrap();
        assert_eq!(
            changed.recv_timeout(std::time::Duration::from_secs(10)),
            Ok(Ok(LidReading::Lid(LidState::Closed)))
        );
    }

    #[test]
    fn maps_logind_state_to_reading() {
        assert_eq!(
            reading_from_logind(true, true),
            LidReading::Lid(LidState::Closed)
        );
        assert_eq!(
            reading_from_logind(true, false),
            LidReading::Lid(LidState::Open)
        );
    }

    #[test]
    fn machine_without_lid_is_no_lid_whatever_logind_says() {
        assert_eq!(reading_from_logind(false, false), LidReading::NoLid);
        assert_eq!(reading_from_logind(false, true), LidReading::NoLid);
    }

    #[test]
    fn lid_switch_directory_decides_presence() {
        let base = std::env::temp_dir().join(format!("crabrandr-lid-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        assert!(!has_lid_switch(&base), "missing directory");
        std::fs::create_dir_all(&base).unwrap();
        assert!(!has_lid_switch(&base), "empty directory");
        std::fs::create_dir(base.join("LID0")).unwrap();
        assert!(has_lid_switch(&base), "directory with a lid");
        std::fs::remove_dir_all(&base).unwrap();
    }
}
