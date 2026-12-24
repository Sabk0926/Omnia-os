//! The client side of `/dev/omnia`, the module's char device.
//!
//! Everything the daemon asks of the kernel goes through here: the ABI check
//! that refuses a module built from a different header, the guard's state,
//! the executor claim and its heartbeat, posting an event, and reading the
//! ring. The record layouts and request numbers live in `omnia-abi`, which has
//! no `unsafe` at all; the `ioctl(2)` calls themselves are the only `unsafe`
//! here, each one passing a buffer of exactly the size its request number
//! encodes, so the kernel's own size check is the backstop.

use std::fs::{File, OpenOptions};
use std::io::{self, Read as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use omnia_abi::ioctl::{
    IOC_ABI, IOC_ACTED, IOC_ACTIONS, IOC_CLAIM, IOC_EMIT, IOC_GUARD, IOC_HEARTBEAT, IOC_SET_GUARD,
    IOC_STATS,
};
use omnia_abi::{abi_compatible, Event, GuardStatus, RawEvent, Stats, ABI_VERSION, EVENT_SIZE};

/// Records read at once. The ring holds 1024; a burst is drained in a few
/// reads without a large buffer sitting idle.
const BATCH: usize = 16;

#[derive(Debug)]
pub struct OmniaDevice {
    file: File,
}

impl OmniaDevice {
    /// Open the device and check that the module speaks this ABI. A module
    /// built from a different header would hand back plausible garbage, so a
    /// mismatch is an error here rather than a surprise later.
    pub fn open(path: &Path) -> io::Result<OmniaDevice> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .open(path)?;
        let device = OmniaDevice { file };
        let version = device.abi()?;
        if !abi_compatible(version) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "the omnia_kmod module speaks ABI {version} and this build speaks \
                     {ABI_VERSION}; reinstall omnia-kmod-dkms and omnia-daemon from the same \
                     release"
                ),
            ));
        }
        Ok(device)
    }

    /// A second handle on the same open file, for a reader thread. It shares
    /// the subscription and the claim, which belong to the open file.
    pub fn try_clone(&self) -> io::Result<OmniaDevice> {
        Ok(OmniaDevice {
            file: self.file.try_clone()?,
        })
    }

    pub fn abi(&self) -> io::Result<u32> {
        let mut version: u32 = 0;
        // SAFETY: IOC_ABI is _IOR(.., u32); the kernel writes exactly four
        // bytes into `version`, which outlives the call.
        self.ioctl(IOC_ABI, std::ptr::addr_of_mut!(version).cast())?;
        Ok(version)
    }

    pub fn stats(&self) -> io::Result<Stats> {
        let mut buffer = [0u8; std::mem::size_of::<Stats>()];
        // SAFETY: IOC_STATS encodes size_of::<Stats>(), and the buffer is
        // exactly that long.
        self.ioctl(IOC_STATS, buffer.as_mut_ptr().cast())?;
        Stats::from_bytes(&buffer).ok_or_else(|| short("stats"))
    }

    pub fn guard(&self) -> io::Result<GuardStatus> {
        let mut buffer = [0u8; std::mem::size_of::<GuardStatus>()];
        // SAFETY: IOC_GUARD encodes size_of::<GuardStatus>(), and the buffer
        // is exactly that long.
        self.ioctl(IOC_GUARD, buffer.as_mut_ptr().cast())?;
        GuardStatus::from_bytes(&buffer).ok_or_else(|| short("guard status"))
    }

    /// Report what the guard loader established. The module accepts this
    /// once per boot and never after an executor has claimed, so EPERM here
    /// means someone reported first.
    pub fn set_guard(&self, status: &GuardStatus) -> io::Result<()> {
        let mut bytes = status.to_bytes();
        // SAFETY: IOC_SET_GUARD encodes size_of::<GuardStatus>(), and
        // `bytes` is exactly that long; the kernel only reads from it.
        self.ioctl(IOC_SET_GUARD, bytes.as_mut_ptr().cast())
    }

    /// Become the one executor. The kernel refuses a second one with EBUSY,
    /// and starts watching for heartbeats.
    pub fn claim(&self) -> io::Result<()> {
        // SAFETY: IOC_CLAIM carries no payload.
        self.ioctl(IOC_CLAIM, std::ptr::null_mut())
    }

    pub fn heartbeat(&self) -> io::Result<()> {
        // SAFETY: IOC_HEARTBEAT carries no payload.
        self.ioctl(IOC_HEARTBEAT, std::ptr::null_mut())
    }

    /// Report one action the executor took; returns the count since boot.
    /// `Unsupported` from a module that does not count.
    pub fn acted(&self) -> io::Result<u64> {
        self.count(IOC_ACTED)
    }

    /// The executor's actions since boot, as the kernel counted them.
    pub fn actions(&self) -> io::Result<u64> {
        self.count(IOC_ACTIONS)
    }

    fn count(&self, request: u32) -> io::Result<u64> {
        let mut count = 0u64;
        // SAFETY: both requests are _IOR(.., u64); the kernel writes exactly
        // eight bytes into `count`.
        match self.ioctl(request, std::ptr::addr_of_mut!(count).cast()) {
            Ok(()) => Ok(count),
            Err(e) if e.raw_os_error() == Some(libc::ENOTTY) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "this omnia_kmod does not count the executor's actions",
            )),
            Err(e) => Err(e),
        }
    }

    /// Post an event into the ring. The kernel overwrites who sent it with
    /// the caller's real identity, and refuses a forged guard denial.
    pub fn emit(&self, event: &Event) -> io::Result<()> {
        let mut bytes = event.encode().to_bytes();
        // SAFETY: IOC_EMIT encodes EVENT_SIZE, and `bytes` is exactly that
        // long; the kernel only reads from it.
        self.ioctl(IOC_EMIT, bytes.as_mut_ptr().cast())
    }

    /// Wait for events and return them. Blocks until at least one arrives.
    pub fn read_events(&mut self) -> io::Result<Vec<Event>> {
        let mut buffer = vec![0u8; EVENT_SIZE * BATCH];
        let read = self.file.read(&mut buffer)?;
        Ok(decode_records(&buffer[..read]))
    }

    /// # Safety contract, for every caller above
    ///
    /// `argument` is either null for a request with no payload, or points to
    /// a live buffer exactly as long as the size `request` encodes.
    fn ioctl(&self, request: u32, argument: *mut libc::c_void) -> io::Result<()> {
        // SAFETY: the descriptor is open for as long as `self` lives, and the
        // callers hold the buffer contract documented above.
        let result = unsafe { libc::ioctl(self.file.as_raw_fd(), request as _, argument) };
        if result < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

fn short(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("short {what} from the module"),
    )
}

/// Whole records from a read. A trailing partial record is the module's bug
/// and is dropped rather than decoded as garbage.
pub fn decode_records(bytes: &[u8]) -> Vec<Event> {
    bytes
        .chunks_exact(EVENT_SIZE)
        .filter_map(RawEvent::from_bytes)
        .map(RawEvent::decode)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use omnia_abi::{EventType, Severity};

    #[test]
    fn records_decode_in_order_and_a_torn_tail_is_dropped() {
        let first = Event::emit(EventType::UnitFail, Severity::Error, "nginx.service");
        let second = Event::emit(EventType::DiskPressure, Severity::Warn, "/").with_args(10, 100);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&first.encode().to_bytes());
        bytes.extend_from_slice(&second.encode().to_bytes());
        bytes.extend_from_slice(&[7u8; 100]);
        let events = decode_records(&bytes);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, EventType::UnitFail);
        assert_eq!(events[0].payload, "nginx.service");
        assert_eq!((events[1].arg0, events[1].arg1), (10, 100));
    }

    #[test]
    fn a_missing_device_is_an_ordinary_error() {
        let err = OmniaDevice::open(Path::new("/nonexistent/omnia")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }
}
