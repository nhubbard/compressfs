// SPDX-License-Identifier: GPL-2.0-only

//! Registration and block-backed mount operations for Linux VFS drivers.

use core::{marker::PhantomData, ptr::NonNull};
use kernel::prelude::*;

// Opaque types. Rust never reads or constructs the C objects.
#[repr(C)]
pub(super) struct RawFileSystemType {
    _private: [u8; 0],
}

#[repr(C)]
pub(super) struct RawFsContext {
    _private: [u8; 0],
}

#[repr(C)]
pub(super) struct RawSuperBlock {
    _private: [u8; 0],
}

unsafe extern "C" {
    fn register_filesystem(fs_type: *mut RawFileSystemType) -> i32;
    fn unregister_filesystem(fs_type: *mut RawFileSystemType) -> i32;
    fn get_tree_bdev(
        context: *mut RawFsContext,
        fill_super: unsafe extern "C" fn(*mut RawSuperBlock, *mut RawFsContext) -> i32,
    ) -> i32;
    fn kill_block_super(sb: *mut RawSuperBlock);
}

/// Owns the registration of a VFS filesystem type.
///
/// # Invariants
///
/// `fs_type` points to a live, registered `struct file_system_type`.
pub(super) struct Registration {
    fs_type: NonNull<RawFileSystemType>,
}

impl Registration {
    /// Registers a prepared VFS filesystem type.
    ///
    /// # Safety
    ///
    /// `fs_type` must point to a valid, exclusively controlled, unregistered
    /// `struct file_system_type`. Its descriptor and callbacks must remain live
    /// until this registration is dropped. The descriptor's module owner must
    /// prevent unload while VFS users still hold references to it. The
    /// registration must be dropped in a sleepable context.
    pub(super) unsafe fn register(fs_type: NonNull<RawFileSystemType>) -> Result<Self> {
        // SAFETY: The caller supplies a live descriptor ready for registration.
        kernel::error::to_result(unsafe { register_filesystem(fs_type.as_ptr()) })?;
        Ok(Self { fs_type })
    }
}

// SAFETY: The registration is not tied to its creating thread. VFS serializes
// registration and removal, and the descriptor stays live until removal.
unsafe impl Send for Registration {}

// SAFETY: A shared reference cannot access or unregister the descriptor.
unsafe impl Sync for Registration {}

impl Drop for Registration {
    fn drop(&mut self) {
        // SAFETY: By the invariant, the descriptor is live and registered.
        unsafe { unregister_filesystem(self.fs_type.as_ptr()) };
    }
}

pub(super) enum GetTree {}
pub(super) enum FillTree {}
pub(super) enum Mounted {}

/// A borrow of a VFS mount context for the duration of its callback.
///
/// # Invariants
///
/// `ptr` points to a live `struct fs_context` for `T` that the current callback may
/// access exclusively.
pub(super) struct MountContext<'a, T: BlockMount, Phase = GetTree> {
    ptr: NonNull<RawFsContext>,
    _borrow: PhantomData<(&'a mut (), fn() -> (T, Phase))>,
}

impl<'a, T: BlockMount> MountContext<'a, T> {
    /// Borrows the mount context passed to a VFS callback.
    ///
    /// # Safety
    ///
    /// `ptr` must point to a live, exclusively accessible VFS mount context for
    /// all of `'a`. The caller must be in a sleepable VFS get_tree callback
    /// for `T`, before the context's tree has been obtained.
    pub(super) unsafe fn from_raw(ptr: *mut RawFsContext) -> Self {
        Self {
            // SAFETY: The caller supplies a live mount context.
            ptr: unsafe { NonNull::new_unchecked(ptr) },
            _borrow: PhantomData,
        }
    }

    /// Gets the tree of an existing block-device mount or fills a new one.
    pub(super) fn get_tree_bdev(self) -> Result<MountContext<'a, T, Mounted>> {
        // SAFETY: The context is live and exclusively borrowed. VFS calls the
        // trampoline synchronously with a new superblock and this context.
        kernel::error::to_result(unsafe { get_tree_bdev(self.ptr.as_ptr(), fill_super::<T>) })?;
        Ok(MountContext {
            ptr: self.ptr,
            _borrow: PhantomData,
        })
    }
}

impl<T: BlockMount, Phase> MountContext<'_, T, Phase> {
    pub(super) fn as_raw(&mut self) -> *mut RawFsContext {
        self.ptr.as_ptr()
    }
}

pub(super) enum New {}
pub(super) enum Unmounting {}

/// A superblock borrowed for a VFS callback.
///
/// # Invariants
///
/// `ptr` points to a live `struct super_block` for `T` for the duration of the
/// current callback phase.
pub(super) struct SuperBlock<'a, T: BlockMount, Phase> {
    ptr: NonNull<RawSuperBlock>,
    _borrow: PhantomData<(&'a mut (), fn() -> (T, Phase))>,
}

impl<T: BlockMount, Phase> SuperBlock<'_, T, Phase> {
    pub(super) fn as_raw(&mut self) -> *mut RawSuperBlock {
        self.ptr.as_ptr()
    }
}

/// Mount and teardown callbacks for a block-device filesystem.
///
/// # Safety
///
/// Success must leave a fully initialized superblock and root dentry for VFS.
/// On failure, the superblock must remain safe for VFS to shut down.
/// `prepare_unmount` must leave the superblock ready for generic block-device
/// shutdown, including after partial initialization. Its returned state must
/// remain valid independently of the superblock until `finish_unmount`.
pub(super) unsafe trait BlockMount: Sized {
    type UnmountState;

    fn fill_super(
        sb: &mut SuperBlock<'_, Self, New>,
        context: &mut MountContext<'_, Self, FillTree>,
    ) -> Result;
    fn prepare_unmount(sb: &mut SuperBlock<'_, Self, Unmounting>) -> Self::UnmountState;
    fn finish_unmount(state: Self::UnmountState);
}

unsafe extern "C" fn fill_super<T: BlockMount>(
    sb: *mut RawSuperBlock,
    context: *mut RawFsContext,
) -> i32 {
    let mut sb = SuperBlock {
        // SAFETY: VFS supplies a live superblock under initialization.
        ptr: unsafe { NonNull::new_unchecked(sb) },
        _borrow: PhantomData,
    };
    let mut context = MountContext {
        // SAFETY: VFS lends the context exclusively for this sleepable callback.
        ptr: unsafe { NonNull::new_unchecked(context) },
        _borrow: PhantomData,
    };
    T::fill_super(&mut sb, &mut context).map_or_else(|error| error.to_errno(), |()| 0)
}

/// Runs a block-device filesystem's teardown around generic VFS shutdown.
///
/// # Safety
///
/// `ptr` must be the live block-backed superblock supplied to the filesystem's
/// VFS kill_sb callback for `T`. The caller must be able to sleep.
pub(super) unsafe fn kill_block_mount<T: BlockMount>(ptr: *mut RawSuperBlock) {
    let state = T::prepare_unmount(&mut SuperBlock {
        // SAFETY: The caller supplies the live superblock to be torn down.
        ptr: unsafe { NonNull::new_unchecked(ptr) },
        _borrow: PhantomData,
    });
    // SAFETY: The VFS callback owns teardown and the trait prepares shutdown.
    unsafe { kill_block_super(ptr) };
    T::finish_unmount(state);
}
