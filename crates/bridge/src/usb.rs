//! Minimal USB I/O on a usbfs file descriptor.
//!
//! The app gets the descriptor from `UsbDeviceConnection.getFileDescriptor()`
//! after the user granted permission; the Java side keeps ownership and closes
//! it. Transfers use `USBDEVFS_BULK`, which the kernel turns into an interrupt
//! transfer for interrupt endpoints (Android's own `bulkTransfer` does the
//! same).

use std::io;
use std::os::raw::{c_uint, c_void};

#[repr(C)]
struct BulkTransfer {
    ep: c_uint,
    len: c_uint,
    timeout: c_uint, // ms
    data: *mut c_void,
}

const fn ioc_readwrite(ty: u8, nr: u8, size: usize) -> u32 {
    (3 << 30) | ((size as u32) << 16) | ((ty as u32) << 8) | nr as u32
}

const USBDEVFS_BULK: u32 = ioc_readwrite(b'U', 2, std::mem::size_of::<BulkTransfer>());

pub struct Usb {
    pub fd: i32,
    pub ep_in: u8,
    pub ep_out: u8,
}

pub enum Read {
    Data(usize),
    Timeout,
}

impl Usb {
    fn transfer(&self, ep: u8, buf: *mut u8, len: usize, timeout_ms: u32) -> io::Result<usize> {
        let mut xfer = BulkTransfer {
            ep: ep as c_uint,
            len: len as c_uint,
            timeout: timeout_ms,
            data: buf.cast(),
        };
        // SAFETY: xfer and the buffer it points to outlive the call; the
        // kernel writes at most `len` bytes into it.
        let n = unsafe { libc::ioctl(self.fd, USBDEVFS_BULK as _, &mut xfer) };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    }

    pub fn read(&self, buf: &mut [u8], timeout_ms: u32) -> io::Result<Read> {
        match self.transfer(self.ep_in, buf.as_mut_ptr(), buf.len(), timeout_ms) {
            Ok(n) => Ok(Read::Data(n)),
            Err(e) if e.raw_os_error() == Some(libc::ETIMEDOUT) => Ok(Read::Timeout),
            Err(e) => Err(e),
        }
    }

    pub fn write(&self, data: &[u8]) -> io::Result<()> {
        let mut copy = data.to_vec();
        let n = self.transfer(self.ep_out, copy.as_mut_ptr(), copy.len(), 1000)?;
        if n != data.len() {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "short USB write"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn ioctl_number_matches_linux_headers() {
        // _IOWR('U', 2, struct usbdevfs_bulktransfer): 24 bytes on 64-bit.
        #[cfg(target_pointer_width = "64")]
        assert_eq!(super::USBDEVFS_BULK, 0xC018_5502);
        #[cfg(target_pointer_width = "32")]
        assert_eq!(super::USBDEVFS_BULK, 0xC010_5502);
    }
}
