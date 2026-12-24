//! The one place that connects to an X server (R-X11-6).
//!
//! `x11rb` reads a `DISPLAY` that is a socket path (`/path` or `unix:path`) as display 0:
//! `x11rb-protocol`, `parse_display/mod.rs`, returns the path as the host with display
//! number 0, and `parse_display/connect_instruction.rs` then ignores the host and connects
//! to the socket of that number. Such a value is refused before `x11rb` sees it.

use x11rb::rust_connection::RustConnection;

use crate::backend::X11ConnectError;

/// Connects to `display`, or to `$DISPLAY` when `None`; returns the connection and the
/// number of the screen the display names. A socket path is refused.
pub fn connect(display: Option<&str>) -> Result<(RustConnection, usize), X11ConnectError> {
    let named = display
        .map(Into::into)
        .or_else(|| std::env::var_os("DISPLAY"));
    if let Some(name) = named.as_deref().map(|name| name.to_string_lossy())
        && is_socket_path(&name)
    {
        return Err(X11ConnectError::SocketPath(name.into_owned()));
    }
    Ok(x11rb::connect(display)?)
}

/// Whether `x11rb` takes `display` for the path of a socket.
fn is_socket_path(display: &str) -> bool {
    display.starts_with('/') || display.starts_with("unix:")
}

#[cfg(test)]
mod tests {
    use x11rb::reexports::x11rb_protocol::parse_display::{
        ConnectAddress, parse_display_with_file_exists_callback,
    };

    use super::*;

    /// Parses only: no connection is made.
    #[test]
    fn every_value_x11rb_takes_for_a_path_is_a_socket_path() {
        for display in ["/run/x/socket", "/run/x/socket.1", "unix:/run/x/socket"] {
            let parsed = parse_display_with_file_exists_callback(display, |_| true).unwrap();
            // The fault: the path is gone, and what is left is display 0.
            assert_eq!(
                parsed.connect_instruction().collect::<Vec<_>>(),
                [ConnectAddress::Socket("/tmp/.X11-unix/X0".into())],
                "{display}"
            );
            assert!(is_socket_path(display), "{display}");
        }
    }

    #[test]
    fn a_display_number_is_not_a_socket_path() {
        for display in [":0", ":1.1", "localhost:10.0", "unix/:0", "tcp/host:0", ""] {
            assert!(!is_socket_path(display), "{display}");
        }
    }

    /// The path cannot exist, so `x11rb` opens nothing even if it gets to see it.
    #[test]
    fn a_socket_path_is_refused_by_name() {
        for display in ["/dev/null/no-x-server:0", "unix:/dev/null/no-x-server"] {
            assert!(!std::path::Path::new(display).exists());
            let error = connect(Some(display)).unwrap_err().to_string();
            assert_eq!(
                error,
                format!(
                    "cannot connect to the X server: the display {display:?} is a socket \
                     path, which is not supported; name it by number, like \":1\""
                )
            );
        }
    }
}
