//! `spsc-bip-buffer` is a single-producer single-consumer circular buffer that always supports
//! writing a contiguous chunk of data. Write requests that cannot fit in an available contiguous
//! area will wait till space is newly available (after the consumer has read the data).
//!
//! `spsc-bip-buffer` is lock-free and uses atomics for coordination.
//!
//! # Example
//!
//! ```
//! use spsc_bip_buffer::bip_buffer_with_len;
//! let (mut writer, mut reader) = bip_buffer_with_len(256);
//! let sender = std::thread::spawn(move || {
//!     for i in 0..128 {
//!         let mut reservation = writer.spin_reserve(8);
//!         reservation.copy_from_slice(&[10, 11, 12, 13, 14, 15, 16, i]);
//!         reservation.send(); // optional, dropping has the same effect
//!     }
//! });
//! let receiver = std::thread::spawn(move || {
//!     for i in 0..128 {
//!         while reader.valid().len() < 8 {}
//!         assert_eq!(&reader.valid()[..8], &[10, 11, 12, 13, 14, 15, 16, i]);
//!         reader.consume(8);
//!     }
//! });
//! sender.join().unwrap();
//! receiver.join().unwrap();
//! ```

#![deny(missing_docs)]

use std::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};
use cache_line_size::CacheAligned;

struct BipBuffer {
    sequestered: Box<dyn std::any::Any>,
    #[cfg(feature = "debug")]
    len: usize,
    read: CacheAligned<AtomicUsize>,
    write: CacheAligned<AtomicUsize>,
    last: CacheAligned<AtomicUsize>,
}

#[cfg(feature = "debug")]
impl BipBuffer {
    fn dbg_info(&self) -> String {
        format!(" read: {:?} -- write: {:?} -- last: {:?}  [len: {:?}] ",
                self.read.0,
                self.write.0,
                self.last.0,
                self.len)
    }
}

/// Represents the send side of the single-producer single-consumer circular buffer.
///
/// `BipBufferWriter` is `Send` so you can move it to the sender thread.
pub struct BipBufferWriter {
    buffer: Arc<BipBuffer>,
    buf: *mut u8,
    len: usize,
    write: usize,
    last: usize,
    priv_read: usize,
}

unsafe impl Send for BipBufferWriter {}

/// Represents the receive side of the single-producer single-consumer circular buffer.
///
/// `BipBufferReader` is `Send` so you can move it to the receiver thread.
pub struct BipBufferReader {
    buffer: Arc<BipBuffer>,
    buf: *mut u8,
    read: usize,
    priv_write: usize,
    priv_last: usize,
}

unsafe impl Send for BipBufferReader {}

/// Creates a new `BipBufferWriter`/`BipBufferReader` pair using the provided underlying storage.
///
/// `BipBufferWriter` and `BipBufferReader` represent the send and receive side of the
/// single-producer single-consumer circular buffer respectively.
///
/// ### Storage
///
/// This method takes ownership of the storage which can be recovered with `try_unwrap` on
/// `BipBufferWriter` or `BipBufferReader`. If both sides of the channel have been dropped
/// (not using `try_unwrap`), the storage is dropped.
pub fn bip_buffer_from<B: std::ops::DerefMut<Target=[u8]>+'static>(from: B) -> (BipBufferWriter, BipBufferReader) {
    let mut sequestered = Box::new(from);
    let len = sequestered.len();
    let buf = sequestered.as_mut_ptr();

    let buffer = Arc::new(BipBuffer {
        sequestered,
        #[cfg(feature = "debug")]
        len,
        read: CacheAligned(AtomicUsize::new(0)),
        write: CacheAligned(AtomicUsize::new(0)),
        last: CacheAligned(AtomicUsize::new(0)),
    });

    (
        BipBufferWriter {
            buffer: buffer.clone(),
            buf,
            len,
            write: 0,
            last: len,
            priv_read: 0,
        },
        BipBufferReader {
            buffer,
            buf,
            read: 0,
            priv_write: 0,
            priv_last: len,
        },
    )
}

/// Creates a new `BipBufferWriter`/`BipBufferReader` pair using a `Vec` of the specified length
/// as underlying storage.
///
/// `BipBufferWriter` and `BipBufferReader` represent the send and receive side of the
/// single-producer single-consumer queue respectively.
pub fn bip_buffer_with_len(len: usize) -> (BipBufferWriter, BipBufferReader) {
    bip_buffer_from(vec![0u8; len].into_boxed_slice())
}

impl BipBuffer {
    // NOTE: Panics if B is not the type of the underlying storage.
    fn into_inner<B: std::ops::DerefMut<Target=[u8]>+'static>(self) -> B {
        let BipBuffer { sequestered, .. } = self;
        *sequestered.downcast::<B>().expect("incorrect underlying type")
    }
}

#[derive(Clone, Copy)]
struct PendingReservation {
    start: usize,
    len: usize,
    wraparound: bool,
}

impl BipBufferWriter {
    #[inline(always)]
    fn try_reserve_with_read(&self, read: usize, len: usize) -> Option<PendingReservation> {
        if self.write >= read {
            if self.len.saturating_sub(self.write) >= len {
                Some(PendingReservation {
                    start: self.write,
                    len,
                    wraparound: false,
                })
            } else if read.saturating_sub(1) >= len {
                Some(PendingReservation {
                    start: 0,
                    len,
                    wraparound: true,
                })
            } else {
                None
            }
        } else if (read - self.write).saturating_sub(1) >= len {
            Some(PendingReservation {
                start: self.write,
                len,
                wraparound: false,
            })
        } else {
            None
        }
    }

    #[inline]
    fn reserve_core(&mut self, len: usize) -> Option<PendingReservation> {
        assert!(len > 0);
        if let Some(res) = self.try_reserve_with_read(self.priv_read, len) {
            return Some(res);
        }
        self.priv_read = self.buffer.read.0.load(Ordering::Acquire);
        self.try_reserve_with_read(self.priv_read, len)
    }

    /// Attempt to reserve the requested number of bytes. If no contiguous `len` bytes are available
    /// in the circular buffer, this method returns `None`: check `spin_reserve` for a method that
    /// busy waits till space is available.
    ///
    /// If successful, it returns a reservation that the sender can use to write data to the buffer.
    /// Dropping the reservation signals completion of the write and makes the data available to the
    /// reader.
    #[inline]
    pub fn reserve(&mut self, len: usize) -> Option<BipBufferWriterReservation<'_>> {
        let reserved = self.reserve_core(len);
        if let Some(PendingReservation { start, len, wraparound }) = reserved {
            Some(BipBufferWriterReservation { writer: self, start, len, wraparound, send_on_drop: true })
        } else {
            None
        }
    }

    /// Reserve the requested number of bytes. This method busy-waits until `len` contiguous bytes
    /// are available in the circular buffer.
    ///
    /// If successful, it returns a reservation that the sender can use to write data to the buffer.
    /// Dropping the reservation signals completion of the write and makes the data available to the
    /// reader.
    ///
    /// ### Busy-waiting
    ///
    /// If the current thread is scheduled on the same core as the receiver, busy-waiting may
    /// compete with the receiver [...]
    #[inline]
    pub fn spin_reserve(&mut self, len: usize) -> BipBufferWriterReservation<'_> {
        assert!(len > 0 && len <= self.len);
        let PendingReservation { start, len, wraparound } = loop {
            if let Some(r) = self.try_reserve_with_read(self.priv_read, len) {
                break r;
            }
            self.priv_read = self.buffer.read.0.load(Ordering::Acquire);
            if let Some(r) = self.try_reserve_with_read(self.priv_read, len) {
                break r;
            }
            core::hint::spin_loop();
        };
        BipBufferWriterReservation { writer: self, start, len, wraparound, send_on_drop: true }
    }

    /// Attempts to recover the underlying storage. B must be the type of the storage passed to
    /// `bip_buffer_from`. If the `BipBufferReader` side still exists, this will fail and return
    /// `Err(self)`. If the `BipBufferReader` side was dropped, this will return the underlying
    /// storage.
    ///
    /// # Panic
    ///
    /// Panics if B is not the type of the underlying storage.
    pub fn try_unwrap<B: std::ops::DerefMut<Target=[u8]>+'static>(self) -> Result<B, Self> {
        let BipBufferWriter { buffer, buf, len, write, last, priv_read } = self;
        match Arc::try_unwrap(buffer) {
            Ok(b) => Ok(b.into_inner()),
            Err(buffer) => Err(BipBufferWriter { buffer, buf, len, write, last, priv_read }),
        }
    }
}

/// A write reservation returned by `reserve` or `spin_reserve`. The sender can access the reserved
/// buffer slice by dererferencing this reservation. Its size is guaranteed to match the requested
/// length in `reserve` or `spin_reserve`.
///
/// There are no guarantees on the contents of the buffer slice when a new reservation is created:
/// the slice may contain stale data or garbage.
///
/// Dropping the reservation (or calling `send`, which consumes `self`) marks the end of the write
/// and informs the reader that the data in this slice can now be read.
///
/// Don't drop the reservation before you're done writing!
///
/// # Examples
/// ```
/// use spsc_bip_buffer::bip_buffer_from;
/// let (mut writer, _) = bip_buffer_from(vec![0u8; 1024]);
/// std::thread::spawn(move || {
///   let mut reservation = writer.spin_reserve(4);
///   reservation[0] = 0xf0;
///   reservation[1] = 0x0f;
///   reservation[2] = 0x00;
///   reservation[3] = 0xee;
///   reservation.send();
/// }).join().unwrap();
/// ```
///
/// ```
/// use spsc_bip_buffer::bip_buffer_from;
/// let (mut writer, _) = bip_buffer_from(vec![0u8; 1024]);
/// std::thread::spawn(move || {
///   let mut reservation = writer.spin_reserve(4);
///   let data = vec![0xf0, 0x0f, 0x00, 0xee];
///   reservation.copy_from_slice(&data[..]);
///   // drop reservation, which sends data
/// }).join().unwrap();
/// ```
pub struct BipBufferWriterReservation<'a> {
    writer: &'a mut BipBufferWriter,
    start: usize,
    len: usize,
    wraparound: bool,
    send_on_drop: bool,
}

impl<'a> core::ops::Deref for BipBufferWriterReservation<'a> {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        unsafe {
            core::slice::from_raw_parts(self.writer.buf.add(self.start), self.len)
        }
    }
}

impl<'a> core::ops::DerefMut for BipBufferWriterReservation<'a> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [u8] {
        unsafe {
            core::slice::from_raw_parts_mut(self.writer.buf.add(self.start), self.len)
        }
    }
}

impl<'a> core::ops::Drop for BipBufferWriterReservation<'a> {
    #[inline]
    fn drop(&mut self) {
        if self.send_on_drop {
            self.send_internal();
        }
    }
}

impl<'a> BipBufferWriterReservation<'a> {
    #[inline]
    fn send_internal(&mut self) {
        if self.len > 0 {
            if self.wraparound {
                self.writer.buffer.last.0.store(self.writer.write, Ordering::Relaxed);
                self.writer.write = 0;
            }
            self.writer.write += self.len;
            if self.writer.write > self.writer.last {
                self.writer.last = self.writer.write;
                self.writer.buffer.last.0.store(self.writer.last, Ordering::Relaxed);
            }
            self.writer.buffer.write.0.store(self.writer.write, Ordering::Release);

            #[cfg(feature = "debug")]
            eprintln!("+++{}", self.writer.buffer.dbg_info());
        }
    }

    /// Disable auto-sending on `drop`. 
    ///
    /// This changes this reservation to not mark the content as ready for the reader when the
    /// reservation is dropped. After `set_manual_send` has been called, the writer needs to
    /// explicitly call `send` to transfer the data to the receiver.
    /// If it fails to do so and the reservation is dropped, no data is sent (this is equivalent
    /// to calling `truncate(0)` on a reservation that sends on `drop`).
    ///
    /// # Examples
    /// ```
    /// use spsc_bip_buffer::bip_buffer_from;
    /// let (mut writer, _) = bip_buffer_from(vec![0u8; 1024]);
    /// std::thread::spawn(move || {
    ///   let mut reservation = writer.spin_reserve(4);
    ///   reservation.set_manual_send();
    ///   reservation[0] = 0xf0;
    ///   reservation[1] = 0x0f;
    ///   // no data sent on drop of `reservation`
    /// }).join().unwrap();
    /// ```
    #[inline]
    pub fn set_manual_send(&mut self) {
        self.send_on_drop = false;
    }

    /// Calling `send` (or simply dropping the reservation) marks the end of the write and informs
    /// the reader that the data in this slice can now be read.
    #[inline]
    pub fn send(mut self) {
        self.send_on_drop = true;
        std::mem::drop(self);
    }

    /// Truncates the reservation to `len`.
    /// This is useful when the reservation is made before the final message length is known: the
    /// sender can reserve a length that is an upper-bound of the expected message size, then write
    /// the actual message to the reservation buffer (possibly through the `Write` trait)
    /// and then truncate the reservation to the actual message length written.
    /// This ensures that only valid bytes are sent on `drop`.
    #[inline]
    pub fn truncate(&mut self, len: usize) {
        assert!(len <= self.len);

        self.len = len;
    }

    /// Cancels the reservation by truncating it to zero length.
    /// Data in the reservation buffer won't be sent, however the buffer contents may re-appear as
    /// garbage in later reservation that overlap the same section of the ring buffer: this is
    /// generally not an issue as the reservation buffer is generally overwritten by the sender.
    #[inline]
    pub fn cancel(&mut self) {
        self.truncate(0);
    }
}

impl BipBufferReader {
    /// Returns a mutable reference to a slice that contains the data written by the writer and not
    /// yet consumed by the reader. This is the receiving end of the circular buffer.
    ///
    /// The caller is free to mutate the data in this slice.
    #[inline]
    pub fn valid(&mut self) -> &mut [u8] {
        #[cfg(feature = "debug")]
        eprintln!("???{}", self.buffer.dbg_info());
        self.priv_write = self.buffer.write.0.load(Ordering::Acquire);

        if self.priv_write >= self.read {
            unsafe {
                core::slice::from_raw_parts_mut(self.buf.add(self.read), self.priv_write - self.read)
            }
        } else {
            self.priv_last = self.buffer.last.0.load(Ordering::Relaxed);
            if self.read == self.priv_last {
                self.read = 0;
                return unsafe {
                    core::slice::from_raw_parts_mut(self.buf, self.priv_write)
                };
            }
            unsafe {
                core::slice::from_raw_parts_mut(self.buf.add(self.read), self.priv_last - self.read)
            }
        }
    }

    /// Consumes the first `len` bytes in `valid`. This marks them as read and they won't be
    /// included in the slice returned by the next invocation of `valid`. This is used to
    /// communicate the reader's progress and free buffer space for future writes.
    #[inline]
    pub fn consume(&mut self, len: usize) -> bool {
        if self.priv_write >= self.read {
            if len <= self.priv_write - self.read {
                self.read += len;
            } else {
                return false;
            }
        } else {
            let remaining = self.priv_last - self.read;
            if len == remaining {
                self.read = 0;
            } else if len <= remaining {
                self.read += len;
            } else {
                return false;
            }
        }
        self.buffer.read.0.store(self.read, Ordering::Release);
        #[cfg(feature = "debug")]
        eprintln!("---{}", self.buffer.dbg_info());
        true
    }

    /// Attempts to recover the underlying storage. B must be the type of the storage passed to
    /// `bip_buffer_from`. If the `BipBufferWriter` side still exists, this will fail and return
    /// `Err(self)`. If the `BipBufferWriter` side was dropped, this will return the underlying
    /// storage.
    ///
    /// # Panic
    ///
    /// Panics if B is not the type of the underlying storage.
    pub fn try_unwrap<B: std::ops::DerefMut<Target=[u8]>+'static>(self) -> Result<B, Self> {
        let BipBufferReader { buffer, buf, read, priv_write, priv_last, } = self;
        match Arc::try_unwrap(buffer) {
            Ok(b) => Ok(b.into_inner()),
            Err(buffer) => Err(BipBufferReader { buffer, buf, read, priv_write, priv_last, }),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::bip_buffer_from;

    #[test]
    fn basic() {
        for i in 0..128 {
            let (mut writer, mut reader) = bip_buffer_from(vec![0u8; 16].into_boxed_slice());
            let sender = std::thread::spawn(move || {
                writer.reserve(8).as_mut().expect("reserve").copy_from_slice(&[10, 11, 12, 13, 14, 15, 16, i]);
            });
            let receiver = std::thread::spawn(move || {
                while reader.valid().len() < 8 {}
                assert_eq!(reader.valid(), &[10, 11, 12, 13, 14, 15, 16, i]);
                reader.consume(8);
            });
            sender.join().unwrap();
            receiver.join().unwrap();
        }
    }

    #[test]
    fn spsc() {
        let (mut writer, mut reader) = bip_buffer_from(vec![0u8; 256].into_boxed_slice());
        let sender = std::thread::spawn(move || {
            for i in 0..128 {
                writer.spin_reserve(8).copy_from_slice(&[10, 11, 12, 13, 14, 15, 16, i]);
            }
        });
        let receiver = std::thread::spawn(move || {
            for i in 0..128 {
                while reader.valid().len() < 8 {}
                assert_eq!(&reader.valid()[..8], &[10, 11, 12, 13, 14, 15, 16, i]);
                reader.consume(8);
            }
        });
        sender.join().unwrap();
        receiver.join().unwrap();
    }

    #[test]
    fn provided_storage() {
        let storage = vec![0u8; 256].into_boxed_slice();
        let (mut writer, mut reader) = bip_buffer_from(storage);
        let sender = std::thread::spawn(move || {
            writer.spin_reserve(8).copy_from_slice(&[10, 11, 12, 13, 14, 15, 16, 17]);
        });
        let receiver = std::thread::spawn(move || {
            while reader.valid().len() < 8 {}
            reader.consume(8);
            reader
        });
        sender.join().unwrap();
        let reader = receiver.join().unwrap();
        let _: Box<[u8]> = reader.try_unwrap().map_err(|_| ()).expect("failed to recover storage");
    }

    #[test]
    #[should_panic]
    fn provided_storage_wrong_type() {
        let storage = vec![0u8; 256].into_boxed_slice();
        let (writer, reader) = bip_buffer_from(storage);
        std::mem::drop(writer);
        let _: Vec<u8> = reader.try_unwrap().map_err(|_| ()).expect("failed to recover storage");
    }

    #[test]
    fn provided_storage_still_alive() {
        let storage = vec![0u8; 256].into_boxed_slice();
        let (writer, reader) = bip_buffer_from(storage);
        let result: Result<Box<[u8]>, _> = reader.try_unwrap();
        assert!(result.is_err());
        std::mem::drop(writer);
    }

    #[test]
    fn static_prime_length() {
        const MSG_LENGTH: u8 = 17; // intentionally prime
        let (mut writer, mut reader) = bip_buffer_from(vec![128u8; 64].into_boxed_slice());
        let sender = std::thread::spawn(move || {
            let mut msg = [0u8; MSG_LENGTH as usize];
            for _ in 0..1024 {
                for i in 0..128u8 {
                    &mut msg[..].copy_from_slice(&[i; MSG_LENGTH as usize][..]);
                    msg[i as usize % (MSG_LENGTH as usize)] = 0;
                    writer.spin_reserve(MSG_LENGTH as usize).copy_from_slice(&msg[..]);
                }
            }
        });
        let receiver = std::thread::spawn(move || {
            let mut msg = [0u8; MSG_LENGTH as usize];
            for _ in 0..1024 {
                for i in 0..128u8 {
                    &mut msg[..].copy_from_slice(&[i; MSG_LENGTH as usize][..]);
                    msg[i as usize % (MSG_LENGTH as usize)] = 0;
                    while reader.valid().len() < (MSG_LENGTH as usize) {}
                    assert_eq!(&reader.valid()[..MSG_LENGTH as usize], &msg[..]);
                    assert!(reader.consume(MSG_LENGTH as usize));
                }
            }
        });
        sender.join().unwrap();
        receiver.join().unwrap();
    }

    #[test]
    fn random_length() {
        use rand::Rng;

        const MAX_LENGTH: usize = 127;
        let (mut writer, mut reader) = bip_buffer_from(vec![0u8; 1024]);
        let sender = std::thread::spawn(move || {
            let mut rng = rand::thread_rng();
            let mut msg = [0u8; MAX_LENGTH];
            for _ in 0..1024 {
                for round in 0..128u8 {
                    let length: u8 = rng.gen_range(1, MAX_LENGTH as u8);
                    msg[0] = length;
                    for i in 1..length {
                        msg[i as usize] = round;
                    }
                    writer.spin_reserve(length as usize).copy_from_slice(&msg[..length as usize]);
                }
            }
        });
        let receiver = std::thread::spawn(move || {
            let mut msg = [0u8; MAX_LENGTH];
            for _ in 0..1024 {
                for round in 0..128u8 {
                    let msg_len = loop {
                        let valid = reader.valid();
                        if valid.len() < 1 { continue; }
                        break valid[0] as usize;
                    };
                    let recv_msg = loop {
                        let valid = reader.valid();
                        if valid.len() < msg_len { continue; }
                        break valid;
                    };
                    msg[0] = msg_len as u8;
                    for i in 1..msg_len {
                        msg[i as usize] = round;
                    }
                    assert_eq!(&recv_msg[..msg_len], &msg[..msg_len]);
                    assert!(reader.consume(msg_len as usize));
                }
            }
        });
        sender.join().unwrap();
        receiver.join().unwrap();
    }

    #[test]
    fn truncate_reserved_buffer() {
        let (mut writer, mut reader) = bip_buffer_from(vec![0u8; 256].into_boxed_slice());
        let sender = std::thread::spawn(move || {
            for i in 0..128 {
                let mut reservation = writer.spin_reserve(8);
                reservation[..5].copy_from_slice(&[10, 11, 12, 13, i]);
                reservation.truncate(5);
            }
        });
        let receiver = std::thread::spawn(move || {
            for i in 0..128 {
                while reader.valid().len() < 5 {}
                assert_eq!(&reader.valid()[..5], &[10, 11, 12, 13, i]);
                reader.consume(5);
            }
        });
        sender.join().unwrap();
        receiver.join().unwrap();
    }

    #[test]
    fn truncate_reserved_buffer_to_zero() {
        // 25 intentionally multiple of message length 
        let (mut writer, mut reader) = bip_buffer_from(vec![0u8; 25].into_boxed_slice());
        let sender = std::thread::spawn(move || {
            for _round in 0..1024 {
                for i in 0..128 {
                    let mut reservation = writer.spin_reserve(5);
                    reservation.copy_from_slice(&[10, 11, 12, 13, i]);
                    if i % 2 == 0 {
                        reservation.cancel();
                    }
                }
            }
        });
        let receiver = std::thread::spawn(move || {
            for _round in 0..1024 {
                for i in 0..128 {
                    if i % 2 != 0 {
                        while reader.valid().len() < 5 {}
                        assert_eq!(&reader.valid()[..5], &[10, 11, 12, 13, i]);
                        reader.consume(5);
                    }
                }
            }
        });
        sender.join().unwrap();
        receiver.join().unwrap();
    }

    #[test]
    fn set_manual_send_of_reservation() {
        // 25 intentionally multiple of message length 
        let (mut writer, mut reader) = bip_buffer_from(vec![0u8; 25].into_boxed_slice());
        let sender = std::thread::spawn(move || {
            for _round in 0..1024 {
                for i in 0..128 {
                    let mut reservation = writer.spin_reserve(5);
                    reservation.set_manual_send();
                    reservation.copy_from_slice(&[10, 11, 12, 13, i]);
                    if i % 2 != 0 {
                        reservation.send();
                    }
                }
            }
        });
        let receiver = std::thread::spawn(move || {
            for _round in 0..1024 {
                for i in 0..128 {
                    if i % 2 != 0 {
                        while reader.valid().len() < 5 {}
                        assert_eq!(&reader.valid()[..5], &[10, 11, 12, 13, i]);
                        reader.consume(5);
                    }
                }
            }
        });
        sender.join().unwrap();
        receiver.join().unwrap();
    }

    #[test]
    fn cached_read_wraparound_and_exact_boundary() {
        let (mut writer, mut reader) = bip_buffer_from(vec![0u8; 16].into_boxed_slice());

        // Fill 10 bytes, reader consumes all 10 so read == write == 10.
        writer.reserve(10).unwrap().copy_from_slice(&[1; 10]);
        assert_eq!(reader.valid(), &[1; 10]);
        assert!(reader.consume(10));

        // 6 bytes remain at tail; requesting 9 must refresh cached read (10),
        // see read - 1 == 9 >= 9, and wrap to [0..9).
        writer.reserve(9).unwrap().copy_from_slice(&[2; 9]);
        // At this point reader.read == 10 == last and write == 9 < read.
        // valid() must wrap reader.read to 0 and immediately expose [0..9).
        assert_eq!(reader.valid(), &[2; 9]);
        // Buffer is now full for another 1-byte write until reader consumes.
        assert!(writer.reserve(1).is_none());
        assert!(reader.consume(9));

        // After reader advances to 9, writer should see 16 - 9 == 7 bytes at tail.
        writer.reserve(7).unwrap().copy_from_slice(&[3; 7]);
        assert_eq!(reader.valid(), &[3; 7]);
        assert!(reader.consume(7));
    }
}
