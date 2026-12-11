//! Minimal USB I/O on a usbfs file descriptor.
//!
//! The app gets the descriptor from `UsbDeviceConnection.getFileDescriptor()`
//! after the user granted permission; the Java side keeps ownership and closes
//! it. Transfers use `USBDEVFS_BULK`, which the kernel turns into an interrupt
//! transfer for interrupt endpoints (Android's own `bulkTransfer` does the
//! same). Android's Java API has no isochronous transfers, so those (and the
//! interface calls around them) go through the usbfs ioctls directly, as
//! libusb does.

use std::io;
use std::os::raw::{c_uint, c_void};

#[repr(C)]
struct BulkTransfer {
    ep: c_uint,
    len: c_uint,
    timeout: c_uint, // ms
    data: *mut c_void,
}

/// `struct usbdevfs_urb` without its trailing iso packet descriptors.
#[repr(C)]
pub struct UrbHeader {
    pub kind: u8,
    pub endpoint: u8,
    pub status: i32,
    pub flags: u32,
    pub buffer: *mut c_void,
    pub buffer_length: i32,
    pub actual_length: i32,
    pub start_frame: i32,
    pub number_of_packets: i32,
    pub error_count: i32,
    pub signr: u32,
    pub usercontext: *mut c_void,
}

/// `struct usbdevfs_iso_packet_desc`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct IsoPacket {
    pub length: u32,
    pub actual_length: u32,
    pub status: u32,
}

/// An isochronous URB with `N` packets, laid out as the kernel expects.
#[repr(C)]
pub struct IsoUrb<const N: usize> {
    pub header: UrbHeader,
    pub packets: [IsoPacket; N],
}

impl<const N: usize> IsoUrb<N> {
    /// An URB for `endpoint` whose packets each take `packet_len` bytes of
    /// `buf`. The caller keeps `buf` alive and in place while it is submitted.
    pub fn new(endpoint: u8, buf: &mut [u8], packet_len: usize, context: usize) -> Box<Self> {
        Box::new(IsoUrb {
            header: UrbHeader {
                kind: URB_TYPE_ISO,
                endpoint,
                status: 0,
                flags: URB_ISO_ASAP,
                buffer: buf.as_mut_ptr().cast(),
                buffer_length: buf.len() as i32,
                actual_length: 0,
                start_frame: 0,
                number_of_packets: N as i32,
                error_count: 0,
                signr: 0,
                usercontext: context as *mut c_void,
            },
            packets: [IsoPacket {
                length: packet_len as u32,
                ..Default::default()
            }; N],
        })
    }
}

#[repr(C)]
struct SetInterface {
    interface: c_uint,
    alt_setting: c_uint,
}

const fn ioc(dir: u32, ty: u8, nr: u8, size: usize) -> u32 {
    (dir << 30) | ((size as u32) << 16) | ((ty as u32) << 8) | nr as u32
}
const NONE: u32 = 0;
const WRITE: u32 = 1;
const READ: u32 = 2;

const USBDEVFS_BULK: u32 = ioc(READ | WRITE, b'U', 2, std::mem::size_of::<BulkTransfer>());
const USBDEVFS_SETINTERFACE: u32 = ioc(READ, b'U', 4, std::mem::size_of::<SetInterface>());
const USBDEVFS_SUBMITURB: u32 = ioc(READ, b'U', 10, std::mem::size_of::<UrbHeader>());
const USBDEVFS_DISCARDURB: u32 = ioc(NONE, b'U', 11, 0);
const USBDEVFS_REAPURB: u32 = ioc(WRITE, b'U', 12, std::mem::size_of::<*mut c_void>());
const USBDEVFS_CLAIMINTERFACE: u32 = ioc(READ, b'U', 15, std::mem::size_of::<c_uint>());
const USBDEVFS_RELEASEINTERFACE: u32 = ioc(READ, b'U', 16, std::mem::size_of::<c_uint>());

const URB_TYPE_ISO: u8 = 0;
const URB_ISO_ASAP: u32 = 0x02;

fn check(ret: i32) -> io::Result<i32> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

/// Interface-level calls and isochronous URBs on a usbfs descriptor.
pub struct Device {
    pub fd: i32,
}

impl Device {
    /// The raw device and configuration descriptors (what
    /// `UsbDeviceConnection.getRawDescriptors()` returns).
    pub fn descriptors(&self) -> io::Result<Vec<u8>> {
        let mut buf = vec![0u8; 4096];
        // SAFETY: buf is valid for buf.len() bytes.
        let n = unsafe { libc::pread(self.fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        buf.truncate(n as usize);
        Ok(buf)
    }

    pub fn claim_interface(&self, number: u8) -> io::Result<()> {
        let n = number as c_uint;
        // SAFETY: the kernel reads one c_uint.
        check(unsafe { libc::ioctl(self.fd, USBDEVFS_CLAIMINTERFACE as _, &n) }).map(drop)
    }

    pub fn release_interface(&self, number: u8) -> io::Result<()> {
        let n = number as c_uint;
        // SAFETY: the kernel reads one c_uint.
        check(unsafe { libc::ioctl(self.fd, USBDEVFS_RELEASEINTERFACE as _, &n) }).map(drop)
    }

    pub fn set_interface(&self, number: u8, alt: u8) -> io::Result<()> {
        let s = SetInterface {
            interface: number as c_uint,
            alt_setting: alt as c_uint,
        };
        // SAFETY: the kernel reads one SetInterface.
        check(unsafe { libc::ioctl(self.fd, USBDEVFS_SETINTERFACE as _, &s) }).map(drop)
    }

    /// Submit an URB.
    ///
    /// # Safety
    ///
    /// The URB and its buffer must stay alive and unmoved until it is reaped.
    pub unsafe fn submit<const N: usize>(&self, urb: &mut IsoUrb<N>) -> io::Result<()> {
        check(libc::ioctl(
            self.fd,
            USBDEVFS_SUBMITURB as _,
            urb as *mut IsoUrb<N>,
        ))
        .map(drop)
    }

    /// Ask the kernel to cancel a submitted URB; it still has to be reaped.
    pub fn discard<const N: usize>(&self, urb: &mut IsoUrb<N>) {
        // SAFETY: the kernel only uses the pointer to look the URB up.
        unsafe { libc::ioctl(self.fd, USBDEVFS_DISCARDURB as _, urb as *mut IsoUrb<N>) };
    }

    /// Wait for a submitted URB to complete and return its `usercontext`.
    pub fn reap(&self) -> io::Result<usize> {
        let mut urb: *mut UrbHeader = std::ptr::null_mut();
        // SAFETY: the kernel writes one pointer, to an URB we submitted.
        check(unsafe { libc::ioctl(self.fd, USBDEVFS_REAPURB as _, &mut urb) })?;
        // SAFETY: urb points at one of our live URBs.
        Ok(unsafe { (*urb).usercontext } as usize)
    }
}

/// An alternate setting with isochronous endpoints (headset audio).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IsoInterface {
    pub number: u8,
    pub alt: u8,
    pub out_ep: u8,
    pub out_max: u16,
    pub in_ep: Option<u8>,
    pub in_max: u16,
}

/// The first non-zero alternate setting with an isochronous OUT endpoint.
pub fn find_iso_interface(desc: &[u8]) -> Option<IsoInterface> {
    let mut found: Option<IsoInterface> = None;
    let mut current: Option<(u8, u8)> = None;
    let mut pos = 0;
    while pos + 2 <= desc.len() {
        let len = desc[pos] as usize;
        if len < 2 || pos + len > desc.len() {
            break;
        }
        let d = &desc[pos..pos + len];
        match d[1] {
            // Interface: a new one ends the search once one was found.
            4 if len >= 9 => {
                if found.is_some_and(|f| f.out_ep != 0) {
                    break;
                }
                current = Some((d[2], d[3]));
                found = None;
            }
            // Endpoint, isochronous (bmAttributes & 3 == 1).
            5 if len >= 7 && d[3] & 0x03 == 1 => {
                if let Some((number, alt)) = current.filter(|&(_, alt)| alt != 0) {
                    let f = found.get_or_insert(IsoInterface {
                        number,
                        alt,
                        out_ep: 0,
                        out_max: 0,
                        in_ep: None,
                        in_max: 0,
                    });
                    let max = u16::from_le_bytes([d[4], d[5]]) & 0x07ff;
                    if d[2] & 0x80 != 0 {
                        f.in_ep = Some(d[2]);
                        f.in_max = max;
                    } else {
                        f.out_ep = d[2];
                        f.out_max = max;
                    }
                }
            }
            _ => {}
        }
        pos += len;
    }
    found.filter(|f| f.out_ep != 0)
}

#[derive(Clone, Copy)]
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
    use super::*;

    #[test]
    fn ioctl_numbers_match_linux_headers() {
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(USBDEVFS_BULK, 0xC018_5502);
            assert_eq!(USBDEVFS_SUBMITURB, 0x8038_550A);
            assert_eq!(USBDEVFS_REAPURB, 0x4008_550C);
            assert_eq!(std::mem::size_of::<UrbHeader>(), 56);
        }
        #[cfg(target_pointer_width = "32")]
        {
            assert_eq!(USBDEVFS_BULK, 0xC010_5502);
            assert_eq!(USBDEVFS_SUBMITURB, 0x802C_550A);
            assert_eq!(USBDEVFS_REAPURB, 0x4004_550C);
            assert_eq!(std::mem::size_of::<UrbHeader>(), 44);
        }
        assert_eq!(USBDEVFS_SETINTERFACE, 0x8008_5504);
        assert_eq!(USBDEVFS_DISCARDURB, 0x0000_550B);
        assert_eq!(USBDEVFS_CLAIMINTERFACE, 0x8004_550F);
        assert_eq!(USBDEVFS_RELEASEINTERFACE, 0x8004_5510);
        assert_eq!(std::mem::size_of::<IsoPacket>(), 12);
    }

    #[test]
    fn finds_the_receivers_audio_alt_setting() {
        // 2dc8:2072 as seen on the Shield: interface 0 (GIP, interrupt
        // 0x02/0x82), interface 1 alt 0 (no endpoints) and alt 1 (iso 0x03
        // OUT 224 bytes, 0x83 IN 128 bytes).
        #[rustfmt::skip]
        let desc = [
            18, 1, 0x00, 0x02, 0xff, 0x47, 0xd0, 64, 0xc8, 0x2d, 0x72, 0x20, 0x14, 0x01, 1, 2, 3, 1,
            9, 2, 0x50, 0x00, 2, 1, 0, 0xa0, 0xfa,
            9, 4, 0, 0, 2, 0xff, 0x47, 0xd0, 0,
            7, 5, 0x02, 0x03, 64, 0, 1,
            7, 5, 0x82, 0x03, 64, 0, 1,
            9, 4, 1, 0, 0, 0xff, 0x47, 0xd0, 0,
            9, 4, 1, 1, 2, 0xff, 0x47, 0xd0, 0,
            7, 5, 0x03, 0x01, 224, 0, 1,
            7, 5, 0x83, 0x01, 128, 0, 1,
        ];
        assert_eq!(
            find_iso_interface(&desc),
            Some(IsoInterface {
                number: 1,
                alt: 1,
                out_ep: 0x03,
                out_max: 224,
                in_ep: Some(0x83),
                in_max: 128,
            })
        );
        assert_eq!(find_iso_interface(&desc[..18 + 9 + 9 + 14]), None);
    }
}
