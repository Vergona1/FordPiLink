//! TAP interface that carries the car's Ethernet frames (the userspace NCM
//! bridge, spec 01 section 5.3 and the bridge of section 1 of the ARCHITECTURE).
//!
//! Creates `/dev/net/tun` in TAP mode without packet information, names it,
//! sets its MAC and brings it up. Frames are read and written one per syscall.

#![allow(unsafe_code)]

use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use tokio::io::unix::AsyncFd;

use crate::UsbError;
use crate::sysfs::io_err;

const TUNSETIFF: libc::c_ulong = 0x4004_54CA;
const IFF_TAP: i16 = 0x0002;
const IFF_NO_PI: i16 = 0x1000;
const SIOCSIFHWADDR: libc::c_ulong = 0x8924;
const SIOCGIFFLAGS: libc::c_ulong = 0x8913;
const SIOCSIFFLAGS: libc::c_ulong = 0x8914;
const IFF_UP: i16 = 0x1;
const ARPHRD_ETHER: u16 = 1;
/// Read buffer size for one TAP frame: a 1514-byte Ethernet frame plus slack.
pub const MAX_FRAME: usize = 2048;

/// `struct ifreq` as the kernel lays it out on 64-bit Linux (40 bytes).
#[repr(C)]
#[derive(Default)]
struct Ifreq {
    name: [u8; 16],
    /// Union payload: flags for TUNSETIFF / SIOC*IFFLAGS; the first two bytes
    /// of a `sockaddr` for SIOCSIFHWADDR (then `data`).
    payload: [u8; 24],
}

/// An open, configured TAP interface.
#[derive(Debug)]
pub struct Tap {
    fd: AsyncFd<OwnedFd>,
    /// Interface name.
    pub name: String,
    /// Kernel interface index.
    pub ifindex: u32,
}

fn ifreq_named(name: &str) -> Result<Ifreq, UsbError> {
    if name.is_empty() || name.len() > 15 {
        return Err(UsbError::Config(format!(
            "TAP name {name:?} must be 1-15 bytes"
        )));
    }
    let mut req = Ifreq::default();
    req.name[..name.len()].copy_from_slice(name.as_bytes());
    Ok(req)
}

fn ioctl_req(
    fd: libc::c_int,
    request: libc::c_ulong,
    req: &mut Ifreq,
    what: &str,
) -> Result<(), UsbError> {
    // SAFETY: `req` is a live `#[repr(C)]` buffer of the kernel's `ifreq` size
    // and the request codes above all read or write exactly that structure.
    let rc = unsafe { libc::ioctl(fd, request as _, req as *mut Ifreq) };
    if rc < 0 {
        return Err(io_err(what.to_owned(), std::io::Error::last_os_error()));
    }
    Ok(())
}

impl Tap {
    /// Creates (or attaches to) the TAP named `name` and sets `mac`.
    pub fn open(name: &str, mac: [u8; 6]) -> Result<Self, UsbError> {
        let path = CString::new("/dev/net/tun").map_err(|_| UsbError::Config("tun path".into()))?;
        // SAFETY: `path` is NUL-terminated and lives across the call.
        let raw = unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            return Err(io_err("open /dev/net/tun", std::io::Error::last_os_error()));
        }
        // SAFETY: `raw` is a freshly opened descriptor that nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };

        let mut req = ifreq_named(name)?;
        req.payload[..2].copy_from_slice(&(IFF_TAP | IFF_NO_PI).to_ne_bytes());
        ioctl_req(fd.as_raw_fd(), TUNSETIFF, &mut req, "TUNSETIFF")?;

        // A plain socket carries the interface ioctls.
        // SAFETY: plain socket(2) call with constant arguments.
        let sock = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
        if sock < 0 {
            return Err(io_err("socket", std::io::Error::last_os_error()));
        }
        // SAFETY: `sock` was just created and is closed exactly once below.
        let sock = unsafe { OwnedFd::from_raw_fd(sock) };

        // sockaddr: family (2 bytes, native order) then 14 bytes of address.
        let mut hw = ifreq_named(name)?;
        hw.payload[..2].copy_from_slice(&ARPHRD_ETHER.to_ne_bytes());
        hw.payload[2..8].copy_from_slice(&mac);
        ioctl_req(sock.as_raw_fd(), SIOCSIFHWADDR, &mut hw, "SIOCSIFHWADDR")?;

        let mut flags = ifreq_named(name)?;
        ioctl_req(sock.as_raw_fd(), SIOCGIFFLAGS, &mut flags, "SIOCGIFFLAGS")?;
        let current = i16::from_ne_bytes([flags.payload[0], flags.payload[1]]);
        flags.payload[..2].copy_from_slice(&(current | IFF_UP).to_ne_bytes());
        ioctl_req(sock.as_raw_fd(), SIOCSIFFLAGS, &mut flags, "SIOCSIFFLAGS")?;

        let c_name = CString::new(name).map_err(|_| UsbError::Config("TAP name".into()))?;
        // SAFETY: `c_name` is NUL-terminated and lives across the call.
        let ifindex = unsafe { libc::if_nametoindex(c_name.as_ptr()) };
        if ifindex == 0 {
            return Err(UsbError::Kernel(format!(
                "TAP {name} has no index after creation"
            )));
        }
        // SAFETY: the descriptor is a tun device we opened ourselves, owned by
        // this `OwnedFd` and registered with no other reactor; it is pollable.
        let fd = unsafe { AsyncFd::register(fd) }.map_err(|e| {
            io_err(
                "register TAP with the reactor",
                std::io::Error::other(e.to_string()),
            )
        })?;
        Ok(Self {
            fd,
            name: name.to_owned(),
            ifindex,
        })
    }

    /// Reads one Ethernet frame into `buf`. Returns its length.
    pub async fn read_frame(&self, buf: &mut [u8]) -> Result<usize, UsbError> {
        loop {
            let mut guard = self
                .fd
                .readable()
                .await
                .map_err(|e| io_err("wait for TAP", e))?;
            let raw = self.fd.get_ref().as_raw_fd();
            let res = guard.try_io(|_| {
                // SAFETY: `buf` is a valid writable slice of the given length.
                let n = unsafe { libc::read(raw, buf.as_mut_ptr().cast(), buf.len()) };
                if n < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            });
            match res {
                Ok(Ok(n)) => return Ok(n),
                Ok(Err(e)) => return Err(io_err("read TAP", e)),
                Err(_would_block) => continue,
            }
        }
    }

    /// Reads one Ethernet frame when one is waiting, without blocking. `None`
    /// when the queue is empty.
    pub fn try_read_frame(&self, buf: &mut [u8]) -> std::io::Result<Option<usize>> {
        // SAFETY: `buf` is a valid writable slice of the given length.
        let n = unsafe {
            libc::read(
                self.fd.get_ref().as_raw_fd(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        if n >= 0 {
            return Ok(Some(n as usize));
        }
        let e = std::io::Error::last_os_error();
        match e.kind() {
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted => Ok(None),
            _ => Err(e),
        }
    }

    /// Writes one Ethernet frame. `Ok(true)` when the kernel took it, `Ok(false)`
    /// when the queue was full and the frame was dropped (the network tolerates
    /// loss and blocking would stall the car's link). Any other error is returned
    /// as the raw `io::Error`, so the caller can tell a dead interface (`EBADF`,
    /// `ENODEV`) from a frame the kernel refused (`EINVAL` for a runt).
    pub fn write_frame(&self, frame: &[u8]) -> std::io::Result<bool> {
        // SAFETY: `frame` is a valid readable slice of the given length.
        let n = unsafe {
            libc::write(
                self.fd.get_ref().as_raw_fd(),
                frame.as_ptr().cast(),
                frame.len(),
            )
        };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::WouldBlock {
                return Ok(false);
            }
            return Err(e);
        }
        Ok(true)
    }
}
