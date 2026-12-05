use crate::{
    calls,
    safe_ref::{Lock, Mut, Ref},
    types::*,
    ContentType, Direction, DirectionImpl, Error, In, Internal, IsTimestamp, MethodImpl, Out,
    Result,
};
use core::{
    marker::PhantomData,
    mem::{ManuallyDrop, MaybeUninit},
    num::NonZeroUsize,
};
use getset::CopyGetters;
use std::{
    collections::VecDeque,
    io::ErrorKind,
    os::unix::io::RawFd,
    sync::atomic::{AtomicBool, Ordering},
};

impl Internal<RequestBuffers> {
    /// Request buffers
    pub fn request(fd: RawFd, type_: BufferType, memory: Memory, count: u32) -> Result<Self> {
        let req_bufs = MaybeUninit::<RequestBuffers>::zeroed();

        unsafe_call!({
            let mut req_bufs = req_bufs.assume_init();
            req_bufs.type_ = type_;
            req_bufs.memory = memory;
            req_bufs.count = count;
            calls::req_bufs(fd, &mut req_bufs).map(|_| req_bufs.into())
        })
    }
}

impl Buffer {
    /// Get timestamp
    pub fn timestamp<T: IsTimestamp>(&self) -> T {
        T::from_time_val(self.timestamp)
    }

    /// Set timestamp
    pub fn set_timestamp<T: IsTimestamp>(&mut self, time: T) {
        self.timestamp = time.into_time_val();
    }

    /// Buffer has time code
    pub fn has_timecode(&self) -> bool {
        self.flags.contains(BufferFlag::TimeCode)
    }

    /// Buffer time code
    pub fn timecode(&self) -> Option<TimeCode> {
        if self.has_timecode() {
            Some(self.timecode)
        } else {
            None
        }
    }

    /// Set time code
    pub fn set_timecode(&mut self, timecode: Option<TimeCode>) {
        if let Some(timecode) = timecode {
            self.timecode = timecode;
            self.flags |= BufferFlag::TimeCode;
        } else {
            self.timecode = unsafe { MaybeUninit::zeroed().assume_init() };
            self.flags &= !BufferFlag::TimeCode;
        }
    }

    /// Is buffer locked by driver
    pub fn is_queued(&self) -> bool {
        self.flags.contains(BufferFlag::Queued)
    }
}

impl core::fmt::Display for Buffer {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        '#'.fmt(f)?;
        self.sequence.fmt(f)?;
        " @".fmt(f)?;
        self.index.fmt(f)?;
        ' '.fmt(f)?;
        self.timestamp.fmt(f)?;
        if self.has_timecode() {
            ' '.fmt(f)?;
            self.timecode.fmt(f)?;
        }
        ' '.fmt(f)?;
        self.type_.fmt(f)?;
        ' '.fmt(f)?;
        self.memory.fmt(f)?;
        ' '.fmt(f)?;
        self.bytes_used.fmt(f)?;
        '/'.fmt(f)?;
        self.length.fmt(f)?;
        if !self.flags.is_none() {
            ' '.fmt(f)?;
            self.flags.fmt(f)?;
        }
        if self.field != Field::None {
            ' '.fmt(f)?;
            self.field.fmt(f)?;
        }
        Ok(())
    }
}

impl Internal<Buffer> {
    /// Instantiate buffer
    pub fn new(type_: BufferType, memory: Memory, index: u32) -> Self {
        let buffer = MaybeUninit::<Buffer>::zeroed();
        let mut buffer = unsafe { buffer.assume_init() };

        buffer.type_ = type_;
        buffer.memory = memory;
        buffer.index = index;

        buffer.into()
    }

    /// Query bufer by index
    pub fn query(&mut self, fd: RawFd) -> Result<()> {
        unsafe_call!(calls::query_buf(fd, self.as_mut()).map(|_| ()))
    }

    /// Queue buffer
    pub fn queue(&mut self, fd: RawFd) -> Result<()> {
        unsafe_call!(calls::q_buf(fd, self.as_mut()).map(|_| ()))
    }

    /// Dequeue buffer
    pub fn dequeue(&mut self, fd: RawFd) -> Result<()> {
        unsafe_call!(calls::dq_buf(fd, self.as_mut()).map(|_| ()))
    }

    pub fn mark_dequeued(&mut self) {
        self.flags &= !BufferFlag::Queued;
    }
}

/// I/O method types
pub trait Method: MethodImpl {
    /// Corresponding memory type
    const MEMORY: Memory;
}

/// Memory mapping
#[derive(Debug, Clone, Copy)]
pub struct Mmap;

impl Method for Mmap {
    const MEMORY: Memory = Memory::Mmap;
}

impl MethodImpl for Mmap {
    fn init(buffer: &Buffer, fd: RawFd) -> Result<*mut u8> {
        use nix::sys::mman::{mmap, MapFlags, ProtFlags};

        let length = NonZeroUsize::new(buffer.length as _).ok_or_else(|| {
            Error::new(ErrorKind::InvalidData, "driver reported zero-length buffer")
        })?;

        unsafe_call!(mmap(
            None,
            length,
            ProtFlags::PROT_READ | ProtFlags::PROT_WRITE,
            MapFlags::MAP_SHARED,
            fd,
            buffer.m.offset as _,
        ))
        .map(|pointer| pointer as _)
    }

    fn done(buffer: &Buffer, pointer: *mut u8) {
        use nix::sys::mman::munmap;

        let _ = unsafe_call!(munmap(pointer as *mut _, buffer.length as _));
    }
}

/// Userspace pointer
#[derive(Debug, Clone, Copy)]
pub struct UserPtr;

impl Method for UserPtr {
    const MEMORY: Memory = Memory::UserPtr;
}

impl MethodImpl for UserPtr {
    fn init(buffer: &Buffer, _fd: RawFd) -> Result<*mut u8> {
        let mut buffer = Vec::<u8>::with_capacity(buffer.length as _);

        let pointer = buffer.as_mut_ptr();

        let _ = ManuallyDrop::new(buffer);

        Ok(pointer)
    }

    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    fn done(buffer: &Buffer, pointer: *mut u8) {
        let _ = unsafe { Vec::<u8>::from_raw_parts(pointer, 0, buffer.length as _) };
    }

    fn update(buffer: &mut Buffer, pointer: *mut u8) {
        buffer.m.userptr = pointer as _;
    }
}

struct BufferState<Met: Method> {
    pointer: *mut u8,
    /// Length of the mapping created for this buffer
    ///
    /// Recorded once when the buffer is queried and never changed afterwards. The
    /// `Buffer` below is replaced by the one the driver returns on every dequeue,
    /// so its `length` and `bytes_used` are not trusted to describe the mapping.
    mapped_len: usize,
    buffer: Internal<Buffer>,
    _phantom: PhantomData<Met>,
}

unsafe impl<Met: Method> Send for BufferState<Met> {}

impl<Met: Method> core::ops::Deref for BufferState<Met> {
    type Target = Buffer;

    fn deref(&self) -> &Self::Target {
        &self.buffer
    }
}

impl<Met: Method> core::ops::DerefMut for BufferState<Met> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.buffer
    }
}

impl<Met: Method> BufferState<Met> {
    fn new(fd: RawFd, buffer: Internal<Buffer>) -> Result<Self> {
        let pointer = Met::init(&buffer, fd)?;
        let mapped_len = buffer.length as usize;

        let data = Self {
            pointer,
            mapped_len,
            buffer,
            _phantom: PhantomData,
        };

        Ok(data)
    }

    fn enqueue(&mut self, fd: RawFd) -> Result<()> {
        self.prepare();
        // add buffer to queue
        self.buffer.queue(fd)
    }

    /// Replace the `length` returned by the driver with the mapped one
    ///
    /// The driver value is not trusted: the driver must be told the size of the
    /// memory which is really owned (e.g. userptr buffers are written by the
    /// driver up to this length) and the mapping must be released with it.
    fn restore_len(&mut self) {
        self.buffer.length = self.mapped_len as _;
    }

    /// Update buffer before enqueueing
    fn prepare(&mut self) {
        self.restore_len();
        // update buffer data
        Met::update(&mut self.buffer, self.pointer);
    }

    fn reuse(&mut self, buffer: Internal<Buffer>) {
        self.buffer = buffer;
    }

    fn mark_dequeued(&mut self) {
        self.buffer.mark_dequeued()
    }

    /// Number of used bytes which is safe to access
    ///
    /// The driver reported `bytes_used` bounded by the mapped length.
    fn len(&self) -> usize {
        clamp_len(self.buffer.bytes_used, self.mapped_len)
    }
}

/// Bound a driver reported size by the length of the mapping
fn clamp_len(reported: u32, mapped_len: usize) -> usize {
    (reported as usize).min(mapped_len)
}

impl<Met: Method> Drop for BufferState<Met> {
    fn drop(&mut self) {
        self.restore_len();
        Met::done(&self.buffer, self.pointer)
    }
}

#[derive(CopyGetters)]
pub struct QueueData<Dir, Met: Method> {
    /// Requested buffers
    buffers: Vec<Ref<Mut<BufferState<Met>>>>,

    /// Dequeued buffers indexes
    dequeued: Mut<VecDeque<u32>>,

    /// Stream on flag
    on: AtomicBool,

    /// Buffers type
    #[getset(get_copy = "pub")]
    buffer_type: Internal<BufferType>,

    _phantom: PhantomData<Dir>,
}

impl<Dir, Met: Method> QueueData<Dir, Met> {
    /// Queue is empty
    pub fn is_empty(&self) -> bool {
        self.buffers.is_empty()
    }

    /// Get actual number of buffers
    pub fn len(&self) -> usize {
        self.buffers.len()
    }
}

impl<Dir, Met: Method> Internal<QueueData<Dir, Met>> {
    /// Create buffers queue
    pub fn new(fd: RawFd, content_type: ContentType, count: u32) -> Result<Self>
    where
        Dir: Direction,
    {
        let buffer_type = Dir::buffer_type(content_type);

        let request_buffers =
            Internal::<RequestBuffers>::request(fd, buffer_type, Met::MEMORY, count)?;

        let count = request_buffers.count;

        let mut buffers = Vec::with_capacity(count as _);

        for index in 0..count {
            let mut buffer = Internal::<Buffer>::new(buffer_type, Met::MEMORY, index);
            buffer.query(fd)?;
            let data = BufferState::new(fd, buffer)?;

            buffers.push(Ref::new(Mut::new(data)));
        }

        Ok(QueueData {
            buffers,
            dequeued: Mut::new(VecDeque::with_capacity(count as _)),
            on: AtomicBool::new(false),
            buffer_type: buffer_type.into(),
            _phantom: PhantomData,
        }
        .into())
    }

    /// Delete buffers queue
    pub fn del(&mut self, fd: RawFd) -> Result<()> {
        self.off(fd)?;

        let _request_buffers =
            Internal::<RequestBuffers>::request(fd, *self.buffer_type, Met::MEMORY, 0)?;

        Ok(())
    }

    /// Is queue started
    #[inline(always)]
    fn is_on(&self) -> bool {
        self.on.load(Ordering::SeqCst)
    }

    /// Start stream
    fn on(&self, fd: RawFd) -> Result<()> {
        let type_ = *self.buffer_type.as_ref() as int;

        unsafe_call!(calls::stream_on(fd, &type_).map(|_| ()))?;

        self.on.store(true, Ordering::SeqCst);

        Ok(())
    }

    /// Stop stream and mark all buffers as dequeued
    fn off(&self, fd: RawFd) -> Result<()> {
        let type_ = *self.buffer_type.as_ref() as int;

        unsafe_call!(calls::stream_off(fd, &type_).map(|_| ()))?;

        self.on.store(false, Ordering::SeqCst);

        // stream_off removes all buffers from both queues
        // and unlocks all buffers as a side effect
        self.dequeue_queued();

        Ok(())
    }

    /// Dequeue all buffers
    fn dequeue_all(&self) {
        for index in 0..self.buffers.len() {
            let buffer_ref = &self.buffers[index];
            if Ref::strong_count(buffer_ref) == 1 {
                buffer_ref.lock().mark_dequeued();
                self.dequeued.lock().push_back(index as _);
            }
        }
    }

    /// Dequeue queued buffers
    fn dequeue_queued(&self) {
        for index in 0..self.buffers.len() {
            let buffer_ref = &self.buffers[index];
            if Ref::strong_count(buffer_ref) == 1 {
                let mut buffer_data = buffer_ref.lock();
                if buffer_data.is_queued() {
                    buffer_data.mark_dequeued();
                    self.dequeued.lock().push_back(index as _);
                }
            }
        }
    }

    /// Dequeue single unused buffer
    fn dequeue_unused(&self) -> Option<BufferRef<Dir, Met>> {
        for index in 0..self.buffers.len() {
            let buffer_ref = &self.buffers[index];
            if Ref::strong_count(buffer_ref) == 1 && !buffer_ref.lock().is_queued() {
                self.dequeued.lock().push_back(index as _);
                return Some(BufferRef::new(buffer_ref));
            }
        }
        None
    }

    /// Enqueue ready dequeued buffers
    fn enqueue_ready(&self, fd: RawFd) -> Result<()> {
        // we need enqueue only first N buffers which is ready
        // (already processed by user)
        while let Some(first) = {
            let dequeued = self.dequeued.lock();
            dequeued.front().copied()
        } {
            let buffer_ref = &self.buffers[first as usize];
            if Ref::strong_count(buffer_ref) == 1 {
                let mut buffer_data = buffer_ref.lock();
                buffer_data.enqueue(fd)?;
                self.dequeued.lock().pop_front();
            } else {
                // stop on first not ready buffer to preserve sequence
                break;
            }
        }

        Ok(())
    }

    /// Try dequeue buffer
    fn dequeue(&self, fd: RawFd) -> Result<BufferRef<Dir, Met>> {
        let mut buffer = Internal::<Buffer>::new(*self.buffer_type, Met::MEMORY, 0);
        buffer.dequeue(fd)?;
        self.claim(buffer)
    }

    /// Take over a buffer which was returned by the driver
    ///
    /// The index comes from the driver, so it is validated rather than trusted.
    /// On error the queue state is left untouched: the driver already gave the
    /// buffer back, but it is not tracked as dequeued.
    fn claim(&self, buffer: Internal<Buffer>) -> Result<BufferRef<Dir, Met>> {
        let index = buffer.index as usize;
        let buffer_ref = self.buffers.get(index).ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidData,
                format!(
                    "driver returned buffer index {} out of range (queue has {} buffers)",
                    index,
                    self.buffers.len()
                ),
            )
        })?;
        if Ref::strong_count(buffer_ref) != 1 {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!("driver returned buffer {} which is still in use", index),
            ));
        }
        // do not hold this lock while locking a buffer, other paths lock in the opposite order
        let listed = self.dequeued.lock().contains(&buffer.index);
        if listed {
            // only a queued buffer can be returned by the driver, and
            // queueing removes it from the dequeued list
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!("driver returned buffer {} which is not queued", index),
            ));
        }
        buffer_ref.lock().reuse(buffer);
        self.dequeued.lock().push_back(index as _);
        Ok(BufferRef::new(buffer_ref))
    }

    /// Get next buffer to read or write
    pub fn next(&self, fd: RawFd) -> Result<BufferRef<Dir, Met>>
    where
        Dir: Direction,
    {
        Dir::next(self, fd)
    }
}

impl DirectionImpl for In {
    fn next<Met: Method>(
        queue: &Internal<QueueData<Self, Met>>,
        fd: RawFd,
    ) -> Result<BufferRef<Self, Met>> {
        if queue.is_on() {
            queue.enqueue_ready(fd)?;
        } else {
            queue.dequeue_all();
            queue.enqueue_ready(fd)?;
            queue.on(fd)?;
        }
        queue.dequeue(fd)
    }
}

impl DirectionImpl for Out {
    fn next<Met: Method>(
        queue: &Internal<QueueData<Self, Met>>,
        fd: RawFd,
    ) -> Result<BufferRef<Self, Met>> {
        queue.enqueue_ready(fd)?;
        if queue.is_on() {
            queue.dequeue(fd)
        } else {
            if let Some(buffer) = queue.dequeue_unused() {
                return Ok(buffer);
            }
            queue.on(fd)?;
            queue.dequeue(fd)
        }
    }
}

pub struct BufferRef<Dir, Met: Method> {
    data: Ref<Mut<BufferState<Met>>>,
    _phantom: PhantomData<Dir>,
}

impl<Dir, Met: Method> BufferRef<Dir, Met> {
    #[inline(always)]
    fn new(data: &Ref<Mut<BufferState<Met>>>) -> Self {
        Self {
            data: data.clone(),
            _phantom: PhantomData,
        }
    }

    /// Get access to buffer data
    pub fn lock(&self) -> BufferData<'_, Dir, Met> {
        BufferData {
            data: self.data.lock(),
            _phantom: PhantomData,
        }
    }

    /// Try get access to buffer data
    pub fn try_lock(&self) -> Option<BufferData<'_, Dir, Met>> {
        Some(BufferData {
            data: self.data.try_lock()?,
            _phantom: PhantomData,
        })
    }
}

impl<Dir, Met: Method> core::fmt::Display for BufferRef<Dir, Met> {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        self.data.lock().buffer.as_ref().fmt(f)
    }
}

pub struct BufferData<'r, Dir, Met: Method> {
    data: Lock<'r, BufferState<Met>>,
    _phantom: PhantomData<Dir>,
}

impl<'r, Dir, Met: Method> core::ops::Deref for BufferData<'r, Dir, Met> {
    type Target = Buffer;

    fn deref(&self) -> &Self::Target {
        &self.data.buffer
    }
}

impl<'r, Met: Method> core::ops::DerefMut for BufferData<'r, Out, Met> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.data.buffer
    }
}

impl<'r, Dir, Met: Method> AsRef<[u8]> for BufferData<'r, Dir, Met> {
    fn as_ref(&self) -> &[u8] {
        // `len()` never exceeds the mapped length
        unsafe { core::slice::from_raw_parts(self.data.pointer, self.len()) }
    }
}

impl<'r, Met: Method> AsMut<[u8]> for BufferData<'r, Out, Met> {
    fn as_mut(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.data.pointer, self.len()) }
    }
}

impl<'r, Met: Method> BufferData<'r, Out, Met> {
    /// Set new size of buffer
    ///
    /// New size should be less than or equal to capacity.
    /// If new size greater than capacity it will be set to be equal to capacity.
    pub fn set_len(&mut self, len: usize) {
        self.data.buffer.bytes_used = len.min(self.data.mapped_len) as _;
    }
}

impl<'r, Dir, Met: Method> BufferData<'r, Dir, Met> {
    /// Check no used bytes in buffer
    pub fn is_empty(&self) -> bool {
        self.data.len() == 0
    }

    /// Get used data of buffer in bytes
    ///
    /// The value reported by the driver (`bytes_used`) is clamped to the
    /// [capacity](Self::capacity), so it is always safe to use as a slice length.
    /// The raw driver value is still available through `Buffer::bytes_used`.
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// Get available buffer capacity in bytes
    ///
    /// This is the length of the memory mapping which was made when the queue
    /// was created. It does not change when the driver reports a different
    /// `length` on dequeue.
    pub fn capacity(&self) -> usize {
        self.data.mapped_len
    }
}

impl<'r, Dir, Met: Method> core::fmt::Display for BufferData<'r, Dir, Met> {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        self.data.buffer.as_ref().fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    thread_local! {
        /// Lengths which were passed to `Heap::done`
        static RELEASED: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
    }

    /// Zero filled heap memory instead of a device mapping
    #[derive(Debug, Clone, Copy)]
    struct Heap;

    impl Method for Heap {
        const MEMORY: Memory = Memory::UserPtr;
    }

    impl MethodImpl for Heap {
        fn init(buffer: &Buffer, _fd: RawFd) -> Result<*mut u8> {
            let data = vec![0xa5u8; buffer.length as usize].into_boxed_slice();
            Ok(Box::into_raw(data) as *mut u8)
        }

        fn done(buffer: &Buffer, pointer: *mut u8) {
            RELEASED.with(|released| released.borrow_mut().push(buffer.length as usize));
            let slice = core::ptr::slice_from_raw_parts_mut(pointer, buffer.length as usize);
            drop(unsafe { Box::from_raw(slice) });
        }
    }

    fn buffer(index: u32, length: u32, bytes_used: u32) -> Internal<Buffer> {
        let mut buffer = Internal::<Buffer>::new(BufferType::VideoCapture, Memory::UserPtr, index);
        buffer.length = length;
        buffer.bytes_used = bytes_used;
        buffer
    }

    /// Queue of `count` buffers mapped with `length` bytes each
    fn queue<Dir>(count: u32, length: u32) -> Internal<QueueData<Dir, Heap>> {
        let buffers = (0..count)
            .map(|index| {
                let state = BufferState::<Heap>::new(-1, buffer(index, length, 0)).unwrap();
                Ref::new(Mut::new(state))
            })
            .collect();

        QueueData {
            buffers,
            dequeued: Mut::new(VecDeque::new()),
            on: AtomicBool::new(false),
            buffer_type: BufferType::VideoCapture.into(),
            _phantom: PhantomData,
        }
        .into()
    }

    #[test]
    fn clamp_len_bounds_reported_size() {
        assert_eq!(clamp_len(0, 16), 0);
        assert_eq!(clamp_len(15, 16), 15);
        assert_eq!(clamp_len(16, 16), 16);
        assert_eq!(clamp_len(17, 16), 16);
        assert_eq!(clamp_len(u32::MAX, 16), 16);
        assert_eq!(clamp_len(1, 0), 0);
    }

    #[test]
    fn bytes_used_above_mapped_len_is_clamped() {
        let queue = queue::<In>(2, 16);

        let buf = queue.claim(buffer(1, 16, 4096)).unwrap();
        let data = buf.lock();

        assert_eq!(data.len(), 16);
        assert_eq!(data.capacity(), 16);
        assert_eq!(data.as_ref().len(), 16);
        assert!(!data.is_empty());
        // the raw driver value stays visible
        assert_eq!(data.bytes_used(), 4096);
    }

    #[test]
    fn bytes_used_within_mapped_len_is_kept() {
        let queue = queue::<In>(1, 16);

        let buf = queue.claim(buffer(0, 16, 5)).unwrap();
        let data = buf.lock();

        assert_eq!(data.len(), 5);
        assert_eq!(data.as_ref(), &[0xa5; 5]);
    }

    #[test]
    fn mapped_len_survives_dequeue_with_different_length() {
        let queue = queue::<In>(1, 16);

        // driver reports a larger `length` than was mapped
        let buf = queue.claim(buffer(0, 1 << 20, 1 << 20)).unwrap();
        let data = buf.lock();

        assert_eq!(data.capacity(), 16);
        assert_eq!(data.len(), 16);
        assert_eq!(data.as_ref().len(), 16);
    }

    #[test]
    fn zero_mapped_len_never_yields_data() {
        let queue = queue::<In>(1, 0);

        let buf = queue.claim(buffer(0, 0, 8)).unwrap();
        let data = buf.lock();

        assert_eq!(data.len(), 0);
        assert!(data.is_empty());
        assert!(data.as_ref().is_empty());
    }

    #[test]
    fn set_len_is_bounded_by_mapped_len() {
        let queue = queue::<Out>(1, 16);

        let buf = queue.claim(buffer(0, 4096, 0)).unwrap();
        let mut data = buf.lock();

        data.set_len(4096);
        assert_eq!(data.bytes_used(), 16);
        assert_eq!(data.len(), 16);
        assert_eq!(data.as_mut().len(), 16);

        data.set_len(3);
        assert_eq!(data.len(), 3);
    }

    #[test]
    fn out_of_range_index_is_an_error() {
        let queue = queue::<In>(2, 16);

        for index in [2, 3, u32::MAX] {
            let err = queue.claim(buffer(index, 16, 0)).err().unwrap();
            assert_eq!(err.kind(), ErrorKind::InvalidData);
        }
        assert!(queue.dequeued.lock().is_empty());
    }

    #[test]
    fn referenced_buffer_is_an_error() {
        let queue = queue::<In>(2, 16);

        let held = queue.claim(buffer(0, 16, 1)).unwrap();
        queue.dequeued.lock().clear();

        let err = queue.claim(buffer(0, 16, 2)).err().unwrap();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        // neither the state nor the dequeued list was touched
        assert_eq!(held.lock().len(), 1);
        assert!(queue.dequeued.lock().is_empty());

        // other buffers are still usable and the held one is claimable after release
        queue.claim(buffer(1, 16, 0)).unwrap();
        drop(held);
        queue.claim(buffer(0, 16, 2)).unwrap();
    }

    #[test]
    fn buffer_returned_twice_is_an_error() {
        let queue = queue::<In>(2, 16);

        drop(queue.claim(buffer(1, 16, 1)).unwrap());

        // the buffer was not queued again, so the driver cannot return it
        let err = queue.claim(buffer(1, 16, 2)).err().unwrap();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert_eq!(queue.buffers[1].lock().len(), 1);
        assert_eq!(queue.dequeued.lock().len(), 1);
    }

    #[test]
    fn claim_marks_buffer_dequeued() {
        let queue = queue::<In>(2, 16);

        queue.claim(buffer(1, 16, 0)).unwrap();

        assert_eq!(
            queue.dequeued.lock().iter().copied().collect::<Vec<_>>(),
            [1]
        );
    }

    #[test]
    fn mapping_is_released_with_original_length() {
        RELEASED.with(|released| released.borrow_mut().clear());

        {
            let queue = queue::<In>(1, 16);
            drop(queue.claim(buffer(0, 4096, 0)).unwrap());
        }

        assert_eq!(RELEASED.with(|released| released.borrow().clone()), [16]);
    }

    #[test]
    fn enqueue_describes_the_mapping_to_the_driver() {
        let queue = queue::<In>(1, 16);

        // driver reports a larger `length` than was mapped
        drop(queue.claim(buffer(0, 1 << 20, 0)).unwrap());

        let mut state = queue.buffers[0].lock();
        assert_eq!(state.length(), 1 << 20);
        // the queue call itself fails on the invalid descriptor, after the update
        assert!(state.enqueue(-1).is_err());
        assert_eq!(state.length(), 16);
    }

    #[test]
    fn mmap_rejects_zero_length_buffer() {
        let err = Mmap::init(&buffer(0, 0, 0), -1).unwrap_err();

        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }
}
