//! Pictures that stay on the GPU: each decoded picture is copied into a texture of a pool, which
//! another Direct3D device can open through an NT handle, and a shared fence tells when the copy
//! is done.

use core::fmt;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::os::windows::io::{AsHandle as _, AsRawHandle as _, BorrowedHandle, FromRawHandle as _, OwnedHandle};
use std::sync::Arc;

use windows::Win32::Foundation::{GENERIC_ALL, HANDLE, LUID};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_FENCE_FLAG_SHARED, D3D11_RESOURCE_MISC_SHARED,
    D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11Device5,
    ID3D11DeviceContext4, ID3D11Fence, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIResource1};
use windows::core::Interface as _;

/// Most textures one decoder keeps for pictures that stay on the GPU.
///
/// A consumer holds a picture until the GPU has read it, which takes a frame or two, and an AVC444
/// frame holds two pictures at once. Eight covers several queued frames; at 2880 x 1808 they take
/// 62 MB of video memory. When all are held, the next picture is copied to memory instead.
pub(super) const SHARED_TEXTURE_LIMIT: usize = 8;

/// Identifies a graphics adapter until the system restarts (a Windows `LUID`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AdapterLuid {
    pub low_part: u32,
    pub high_part: i32,
}

impl From<LUID> for AdapterLuid {
    fn from(luid: LUID) -> Self {
        Self {
            low_part: luid.LowPart,
            high_part: luid.HighPart,
        }
    }
}

/// Ids of shared textures and fences: unique in the process, never reused.
fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Counts the NT handles a decoder's shared textures and fence hold open.
#[derive(Debug, Clone, Default)]
pub(super) struct HandleCount(Arc<AtomicUsize>);

impl HandleCount {
    #[cfg(test)]
    pub(super) fn get(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

/// An NT handle this crate created, closed when the last picture or pool entry referring to it
/// is dropped.
struct CountedHandle {
    handle: OwnedHandle,
    count: HandleCount,
}

impl CountedHandle {
    fn new(handle: HANDLE, count: &HandleCount) -> Self {
        // SAFETY: `handle` was just created for this process, nothing else owns it, and it is
        // closed exactly once, by `OwnedHandle`.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle.0) };
        Self::adopt(handle, count)
    }

    fn adopt(handle: OwnedHandle, count: &HandleCount) -> Self {
        count.0.fetch_add(1, Ordering::SeqCst);
        Self {
            handle,
            count: count.clone(),
        }
    }

    fn borrow(&self) -> BorrowedHandle<'_> {
        self.handle.as_handle()
    }
}

impl Drop for CountedHandle {
    fn drop(&mut self) {
        // The handle itself closes right after, when the field is dropped.
        self.count.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A pool texture's NT handle. The texture takes the next picture only once nothing but the
/// pool holds this.
struct TextureShare {
    id: u64,
    handle: CountedHandle,
}

/// The decoder's fence and its NT handle.
struct FenceShare {
    id: u64,
    handle: CountedHandle,
}

/// A decoded NV12 picture in a texture that other Direct3D 11 and 12 devices can open.
///
/// The decoder copies each picture into a texture of its own pool, created with
/// `D3D11_RESOURCE_MISC_SHARED | D3D11_RESOURCE_MISC_SHARED_NTHANDLE`, and then signals a shared
/// fence with [`SharedNv12Picture::fence_value`]. A consumer opens the texture once by its handle
/// (`ID3D12Device::OpenSharedHandle`, `ID3D11Device1::OpenSharedResource1`), keeps it by
/// [`SharedNv12Picture::texture_id`], and makes its GPU wait for the fence value before it reads
/// the texture. The texture holds the picture at its top left corner: luma in plane 0, chroma
/// (U, V interleaved) in plane 1.
///
/// The picture is reference counted: clones share it, and the texture stays reserved for this
/// picture until the last clone is dropped. Only then may the decoder copy a later picture into
/// it, so a consumer must hold the picture until its GPU has finished reading the texture, not
/// just until it has submitted the reads. The handles stay open as long as any picture refers to
/// them, even after the decoder is dropped; they are borrowed, never to be closed by the consumer.
/// An opened texture outlives the handle and the pool, so a consumer can keep it by id for as long
/// as it likes; ids are never reused.
///
/// Open the texture while the decoder that made the picture is alive, as a graphics pipeline
/// handler does when it takes the picture. On one driver (Qualcomm Adreno X2-90) a texture first
/// opened after its decoder was dropped did not hold the picture, although its handle was open
/// and its fence had reached the value.
#[derive(Clone)]
pub struct SharedNv12Picture {
    texture: Arc<TextureShare>,
    fence: Arc<FenceShare>,
    fence_value: u64,
    width: u32,
    height: u32,
    adapter: AdapterLuid,
}

impl SharedNv12Picture {
    /// The NT handle of the texture holding the picture.
    pub fn texture_handle(&self) -> BorrowedHandle<'_> {
        self.texture.handle.borrow()
    }

    /// Identifies the texture: the same id is the same texture, holding a later picture.
    pub fn texture_id(&self) -> u64 {
        self.texture.id
    }

    /// Picture width in pixels: that of the decoder's YUV pictures, whole macroblocks, so it can
    /// exceed the stream's visible width. The texture is at least this size.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Picture height in pixels, like [`SharedNv12Picture::width`].
    pub fn height(&self) -> u32 {
        self.height
    }

    /// The NT handle of the decoder's shared fence (`ID3D11Fence`, opened in Direct3D 12 as an
    /// `ID3D12Fence`).
    pub fn fence_handle(&self) -> BorrowedHandle<'_> {
        self.fence.handle.borrow()
    }

    /// Identifies the fence, like [`SharedNv12Picture::texture_id`] the texture.
    pub fn fence_id(&self) -> u64 {
        self.fence.id
    }

    /// The fence reaches this value once the picture is in the texture.
    pub fn fence_value(&self) -> u64 {
        self.fence_value
    }

    /// The adapter of the decoder's device, which a device opening the texture must share.
    pub fn adapter_luid(&self) -> AdapterLuid {
        self.adapter
    }

    /// A picture made of handles from elsewhere, for tests of code that consumes pictures.
    #[cfg(feature = "test-support")]
    #[expect(
        clippy::too_many_arguments,
        reason = "every part of a picture, as its accessors return them"
    )]
    pub fn from_parts(
        texture: OwnedHandle,
        texture_id: u64,
        fence: OwnedHandle,
        fence_id: u64,
        fence_value: u64,
        width: u32,
        height: u32,
        adapter: AdapterLuid,
    ) -> Self {
        let count = HandleCount::default();
        Self {
            texture: Arc::new(TextureShare {
                id: texture_id,
                handle: CountedHandle::adopt(texture, &count),
            }),
            fence: Arc::new(FenceShare {
                id: fence_id,
                handle: CountedHandle::adopt(fence, &count),
            }),
            fence_value,
            width,
            height,
            adapter,
        }
    }
}

impl fmt::Debug for SharedNv12Picture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedNv12Picture")
            .field("texture_id", &self.texture.id)
            .field("texture_handle", &self.texture.handle.borrow().as_raw_handle())
            .field("fence_id", &self.fence.id)
            .field("fence_value", &self.fence_value)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("adapter", &self.adapter)
            .finish()
    }
}

/// A texture of the pool.
struct PoolTexture {
    texture: ID3D11Texture2D,
    share: Arc<TextureShare>,
    size: (u32, u32),
}

impl PoolTexture {
    fn new(device: &ID3D11Device, (width, height): (u32, u32), count: &HandleCount) -> windows::core::Result<Self> {
        let description = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: flag_bits(D3D11_BIND_SHADER_RESOURCE.0),
            CPUAccessFlags: 0,
            MiscFlags: flag_bits(D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0),
        };
        let mut texture = None;
        // SAFETY: valid device; the description and the out pointer are valid locals.
        unsafe { device.CreateTexture2D(&description, None, Some(&mut texture)) }?;
        let texture = texture.ok_or_else(windows::core::Error::empty)?;
        let resource: IDXGIResource1 = texture.cast()?;
        let access = DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0;
        // SAFETY: valid resource created shareable with an NT handle; no name and default security.
        let handle = unsafe { resource.CreateSharedHandle(None, access, None) }?;
        Ok(Self {
            share: Arc::new(TextureShare {
                id: next_id(),
                handle: CountedHandle::new(handle, count),
            }),
            texture,
            size: (width, height),
        })
    }

    /// Whether only the pool holds the texture.
    fn is_free(&mut self) -> bool {
        Arc::get_mut(&mut self.share).is_some()
    }
}

/// Holds the device's multithread lock while alive.
struct DeviceLock<'a>(&'a ID3D11Multithread);

impl<'a> DeviceLock<'a> {
    fn enter(multithread: &'a ID3D11Multithread) -> Self {
        // SAFETY: valid interface; balanced by `Leave` in `Drop`.
        unsafe { multithread.Enter() };
        Self(multithread)
    }
}

impl Drop for DeviceLock<'_> {
    fn drop(&mut self) {
        // SAFETY: balances the `Enter` in `DeviceLock::enter`.
        unsafe { self.0.Leave() };
    }
}

/// The decoder's side of pictures that stay on the GPU: the pool of shared textures and the
/// shared fence. Lives on the decoder's worker thread.
pub(super) struct SharedOutput {
    device: ID3D11Device,
    context: ID3D11DeviceContext4,
    multithread: ID3D11Multithread,
    fence: ID3D11Fence,
    fence_share: Arc<FenceShare>,
    fence_value: u64,
    adapter: AdapterLuid,
    textures: Vec<PoolTexture>,
    limit: usize,
    handles: HandleCount,
}

impl SharedOutput {
    /// Prepares shared pictures on `device`, which the transform decodes on and which must be
    /// multithread protected. Fails when the device cannot share NV12 textures or fences.
    pub(super) fn new(
        device: &ID3D11Device,
        adapter: AdapterLuid,
        limit: usize,
        handles: HandleCount,
    ) -> windows::core::Result<Self> {
        // SAFETY: valid device.
        let context: ID3D11DeviceContext4 = unsafe { device.GetImmediateContext() }?.cast()?;
        let multithread: ID3D11Multithread = device.cast()?;
        let device5: ID3D11Device5 = device.cast()?;
        let mut fence: Option<ID3D11Fence> = None;
        // SAFETY: valid device; the out pointer is a valid local.
        unsafe { device5.CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut fence) }?;
        let fence = fence.ok_or_else(windows::core::Error::empty)?;
        // SAFETY: valid fence created shared; no name and default security.
        let fence_handle = unsafe { fence.CreateSharedHandle(None, GENERIC_ALL.0, None) }?;
        let fence_share = Arc::new(FenceShare {
            id: next_id(),
            handle: CountedHandle::new(fence_handle, &handles),
        });
        // Finds out now, not at the first picture, whether the device shares NV12 textures.
        drop(PoolTexture::new(device, (64, 64), &handles)?);
        Ok(Self {
            device: device.clone(),
            context,
            multithread,
            fence,
            fence_share,
            fence_value: 0,
            adapter,
            textures: Vec::new(),
            limit,
            handles,
        })
    }

    /// Copies the `width` x `height` picture in `source`'s `subresource` into a free texture of
    /// the pool and signals the fence after it. `None` when every texture the pool may have is
    /// held by a picture.
    pub(super) fn copy(
        &mut self,
        source: &ID3D11Texture2D,
        subresource: u32,
        width: u32,
        height: u32,
    ) -> windows::core::Result<Option<SharedNv12Picture>> {
        // NV12 textures have an even size.
        let size = (width.next_multiple_of(2), height.next_multiple_of(2));
        let Some(index) = self.free_texture(size)? else {
            return Ok(None);
        };
        let mut source_description = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: valid texture; the out pointer is a valid local.
        unsafe { source.GetDesc(&mut source_description) };
        let region = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: size.0.min(source_description.Width),
            bottom: size.1.min(source_description.Height),
            back: 1,
        };
        let target = &self.textures[index];
        self.fence_value += 1;
        {
            let _lock = DeviceLock::enter(&self.multithread);
            // SAFETY: valid textures on this device, both NV12; the region lies within both.
            unsafe {
                self.context
                    .CopySubresourceRegion(&target.texture, 0, 0, 0, 0, source, subresource, Some(&region));
            }
            // SAFETY: valid context and fence of this device.
            unsafe { self.context.Signal(&self.fence, self.fence_value) }?;
            // The consumer's GPU waits for the signal, which must therefore reach this GPU.
            // SAFETY: valid context.
            unsafe { self.context.Flush() };
        }
        Ok(Some(SharedNv12Picture {
            texture: Arc::clone(&target.share),
            fence: Arc::clone(&self.fence_share),
            fence_value: self.fence_value,
            width,
            height,
            adapter: self.adapter,
        }))
    }

    /// The index of a texture of `size` that no picture holds, made when the pool may grow.
    fn free_texture(&mut self, size: (u32, u32)) -> windows::core::Result<Option<usize>> {
        // Textures of another size are dropped once free: the stream changed its size.
        self.textures
            .retain_mut(|texture| texture.size == size || !texture.is_free());
        if let Some(index) = self
            .textures
            .iter_mut()
            .position(|texture| texture.size == size && texture.is_free())
        {
            return Ok(Some(index));
        }
        if self.textures.len() >= self.limit {
            return Ok(None);
        }
        self.textures.push(PoolTexture::new(&self.device, size, &self.handles)?);
        Ok(Some(self.textures.len() - 1))
    }
}

fn flag_bits(flag: i32) -> u32 {
    u32::from_ne_bytes(flag.to_ne_bytes())
}
