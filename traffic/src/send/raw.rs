//! `AF_PACKET`/`SOCK_RAW` frame sender built on `sendmmsg`.
//!
//! This is the only module allowed to use unsafe code (see the crate-level
//! `deny(unsafe_code)`); every unsafe block carries its own `// SAFETY:` note.

#![allow(unsafe_code)]

use std::{
    ffi::CString,
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
};

use super::{BATCH, BatchResult, FailureKind, Sender};

/// A bound `AF_PACKET` raw socket for one network interface.
pub struct RawSender {
    fd: OwnedFd,
    ifindex: u32,
    iface: String,
}

impl RawSender {
    /// Resolve `iface`, open a non-blocking `AF_PACKET`/`SOCK_RAW` socket and
    /// bind it to the interface.
    pub fn open(iface: &str) -> io::Result<Self> {
        let name = CString::new(iface).map_err(|_| invalid("interface name contains NUL"))?;
        // SAFETY: `name` is a valid NUL-terminated string that outlives the call;
        // `if_nametoindex` only reads it.
        let raw = unsafe { libc::if_nametoindex(name.as_ptr()) };
        if raw == 0 {
            let err = io::Error::last_os_error();
            return Err(if err.raw_os_error().unwrap_or(0) == 0 {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("interface {iface} not found"),
                )
            } else {
                open_error(iface, "resolve interface", err)
            });
        }
        let ifindex = raw;
        // SAFETY: `socket(2)` takes only integer arguments and returns a new
        // descriptor or -1; the protocol is `htons(ETH_P_ALL)`.
        let fd = unsafe {
            libc::socket(
                libc::AF_PACKET,
                libc::SOCK_RAW | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                i32::from((libc::ETH_P_ALL as u16).to_be()),
            )
        };
        if fd < 0 {
            return Err(open_error(
                iface,
                "open AF_PACKET raw socket",
                io::Error::last_os_error(),
            ));
        }
        // SAFETY: `fd` is a freshly created descriptor owned by this function;
        // `OwnedFd` takes exclusive ownership and closes it on drop.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: `sockaddr_ll` is a plain C struct; all-zero is a valid value,
        // and the fields read by `bind` are assigned right after.
        let mut addr: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
        addr.sll_family = libc::AF_PACKET as u16;
        addr.sll_protocol = (libc::ETH_P_ALL as u16).to_be();
        addr.sll_ifindex = ifindex as libc::c_int;
        // SAFETY: `fd` is an open socket, `addr` is a fully initialized
        // `sockaddr_ll` and the length matches its size; `bind` only reads it.
        let rc = unsafe {
            libc::bind(
                fd.as_raw_fd(),
                std::ptr::addr_of!(addr).cast::<libc::sockaddr>(),
                std::mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            return Err(open_error(
                iface,
                "bind AF_PACKET socket",
                io::Error::last_os_error(),
            ));
        }
        Ok(Self {
            fd,
            ifindex,
            iface: iface.to_string(),
        })
    }

    /// Interface name this socket is bound to.
    pub fn interface(&self) -> &str {
        &self.iface
    }

    /// Resolved interface index.
    pub fn ifindex(&self) -> u32 {
        self.ifindex
    }

    /// Submit up to [`BATCH`] frames in one `sendmmsg` call.
    ///
    /// Frames are Ethernet frames built by `frame::build`; nothing is padded
    /// or modified here.
    pub fn send_batch(&mut self, frames: &[&[u8]]) -> BatchResult {
        if frames.is_empty() {
            return BatchResult::ok(0);
        }
        if frames.len() > BATCH {
            return BatchResult {
                sent: 0,
                short: 0,
                unsent: frames.len(),
                partial: false,
                failure: Some(FailureKind::Fatal),
                error: Some(invalid(format!(
                    "batch of {} frames exceeds limit {BATCH}",
                    frames.len()
                ))),
            };
        }
        let n = frames.len();
        let mut iov: [libc::iovec; BATCH] = std::array::from_fn(|_| libc::iovec {
            iov_base: std::ptr::null_mut(),
            iov_len: 0,
        });
        // SAFETY: zeroed `sockaddr_ll` is a valid value; it is filled in below.
        let mut addr: [libc::sockaddr_ll; BATCH] =
            std::array::from_fn(|_| unsafe { std::mem::zeroed() });
        // SAFETY: zeroed `mmsghdr` is a valid value; every field used by the
        // call is assigned for the first `n` entries below.
        let mut msgs: [libc::mmsghdr; BATCH] =
            std::array::from_fn(|_| unsafe { std::mem::zeroed() });
        for i in 0..n {
            iov[i] = libc::iovec {
                iov_base: frames[i].as_ptr() as *mut libc::c_void,
                iov_len: frames[i].len(),
            };
            addr[i].sll_family = libc::AF_PACKET as u16;
            addr[i].sll_protocol = (libc::ETH_P_ALL as u16).to_be();
            addr[i].sll_ifindex = self.ifindex as libc::c_int;
            msgs[i].msg_hdr.msg_name = std::ptr::addr_of_mut!(addr[i]).cast();
            msgs[i].msg_hdr.msg_namelen =
                std::mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t;
            msgs[i].msg_hdr.msg_iov = std::ptr::addr_of_mut!(iov[i]);
            msgs[i].msg_hdr.msg_iovlen = 1;
            msgs[i].msg_hdr.msg_control = std::ptr::null_mut();
            msgs[i].msg_hdr.msg_controllen = 0;
            msgs[i].msg_hdr.msg_flags = 0;
            msgs[i].msg_len = 0;
        }
        // SAFETY: `self.fd` is an open packet socket owned by `self`;
        // `msgs[..n]` is fully initialized and each entry points into the live
        // `iov`/`addr` arrays declared above; the kernel only reads the frame
        // slices and writes `msg_len` in `msgs`.
        let rc =
            unsafe { libc::sendmmsg(self.fd.as_raw_fd(), msgs.as_mut_ptr(), n as libc::c_uint, 0) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            let kind = classify(err.raw_os_error().unwrap_or(0));
            return BatchResult {
                sent: 0,
                short: 0,
                unsent: n,
                partial: false,
                failure: Some(kind),
                error: Some(err),
            };
        }
        let consumed = (rc as usize).min(n);
        let mut sent = 0;
        let mut short = 0;
        for i in 0..consumed {
            if msgs[i].msg_len as usize == frames[i].len() {
                sent += 1;
            } else {
                short += 1;
            }
        }
        let unsent = n - consumed;
        BatchResult {
            sent,
            short,
            unsent,
            partial: consumed > 0 && unsent > 0,
            failure: None,
            error: None,
        }
    }
}

impl Sender for RawSender {
    fn send_batch(&mut self, frames: &[&[u8]]) -> BatchResult {
        RawSender::send_batch(self, frames)
    }
}

/// Classify an errno from `sendmmsg`.
pub(crate) fn classify(errno: i32) -> FailureKind {
    if errno == libc::EAGAIN || errno == libc::EWOULDBLOCK {
        FailureKind::WouldBlock
    } else if errno == libc::EINTR || errno == libc::ENOBUFS {
        FailureKind::Retryable
    } else {
        FailureKind::Fatal
    }
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

fn open_error(iface: &str, action: &str, err: io::Error) -> io::Error {
    match err.raw_os_error() {
        Some(libc::EPERM | libc::EACCES) => io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{action} on interface {iface}: requires CAP_NET_RAW \
                 (run in a privileged container or as root): {err}"
            ),
        ),
        Some(libc::ENODEV | libc::ENXIO | libc::ENOENT) => io::Error::new(
            io::ErrorKind::NotFound,
            format!("interface {iface} not found: {err}"),
        ),
        _ => io::Error::new(err.kind(), format!("{action} on interface {iface}: {err}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errno_classification() {
        assert_eq!(classify(libc::EAGAIN), FailureKind::WouldBlock);
        assert_eq!(classify(libc::EINTR), FailureKind::Retryable);
        assert_eq!(classify(libc::ENOBUFS), FailureKind::Retryable);
        assert_eq!(classify(libc::EINVAL), FailureKind::Fatal);
        assert_eq!(classify(libc::EPERM), FailureKind::Fatal);
    }

    #[test]
    fn open_rejects_nul_name() {
        let err = RawSender::open("bad\0name").err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn missing_interface_is_not_found() {
        let err = RawSender::open("e11-no-such-iface0").err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::NotFound, "{err}");
        let msg = err.to_string();
        assert!(msg.contains("e11-no-such-iface0"), "{msg}");
        assert!(msg.contains("not found"), "{msg}");
    }

    #[test]
    fn loopback_open_succeeds_or_reports_privilege() {
        match RawSender::open("lo") {
            Ok(mut sender) => {
                // Running with CAP_NET_RAW: the socket is usable and reports
                // the real loopback index.
                assert_eq!(sender.interface(), "lo");
                assert_ne!(sender.ifindex(), 0);
                assert!(sender.send_batch(&[]).error.is_none());
            }
            Err(err) => {
                // Unprivileged L0 run: the diagnostic must name the missing
                // capability instead of a bare EPERM.
                assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
                let msg = err.to_string();
                assert!(msg.contains("CAP_NET_RAW"), "{msg}");
                assert!(msg.contains("lo"), "{msg}");
            }
        }
    }
}
