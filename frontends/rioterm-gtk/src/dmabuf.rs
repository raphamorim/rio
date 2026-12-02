//! GTK's dmabuf textures (GTK 4.14), found at run time. The app builds
//! against GTK 4.6, what the release runners ship, so the same binary
//! runs everywhere and draws on the GPU wherever the GTK it runs on is
//! new enough to take Sugarloaf's frames as dmabufs. The functions come
//! from the GTK library already loaded in the process, with their C
//! signatures from gdkdmabufformats.h and gdkdmabuftexturebuilder.h.

use gtk::glib::translate::{from_glib_full, ToGlibPtr};
use gtk::{gdk, glib};
use std::ffi::{c_int, c_uint, c_void, CStr};
use std::os::fd::AsRawFd;
use std::sync::{Arc, Mutex, OnceLock};

type Ptr = *mut c_void;
type DestroyNotify = unsafe extern "C" fn(Ptr);

struct Api {
    display_get_dmabuf_formats: unsafe extern "C" fn(Ptr) -> Ptr,
    formats_get_n_formats: unsafe extern "C" fn(Ptr) -> usize,
    formats_get_format: unsafe extern "C" fn(Ptr, usize, *mut u32, *mut u64),
    builder_new: unsafe extern "C" fn() -> Ptr,
    set_display: unsafe extern "C" fn(Ptr, Ptr),
    set_width: unsafe extern "C" fn(Ptr, c_uint),
    set_height: unsafe extern "C" fn(Ptr, c_uint),
    set_fourcc: unsafe extern "C" fn(Ptr, u32),
    set_modifier: unsafe extern "C" fn(Ptr, u64),
    set_premultiplied: unsafe extern "C" fn(Ptr, glib::ffi::gboolean),
    set_n_planes: unsafe extern "C" fn(Ptr, c_uint),
    set_fd: unsafe extern "C" fn(Ptr, c_uint, c_int),
    set_offset: unsafe extern "C" fn(Ptr, c_uint, c_uint),
    set_stride: unsafe extern "C" fn(Ptr, c_uint, c_uint),
    build: unsafe extern "C" fn(
        Ptr,
        Option<DestroyNotify>,
        Ptr,
        *mut *mut glib::ffi::GError,
    ) -> Ptr,
}

fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| {
        /// The function `name`, as the pointer type `F`.
        ///
        /// SAFETY: `F` must be the function's C signature.
        unsafe fn find<F: Copy>(name: &CStr) -> Option<F> {
            const { assert!(size_of::<F>() == size_of::<*mut c_void>()) };
            // SAFETY: a lookup by name among the loaded libraries.
            let symbol = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
            // SAFETY: a function pointer of the size checked above.
            (!symbol.is_null()).then(|| unsafe { std::mem::transmute_copy(&symbol) })
        }
        macro_rules! load {
            ($($field:ident = $name:literal),* $(,)?) => {
                Api {
                    // SAFETY: each symbol is the GTK function of that name,
                    // and the field's type is its C signature.
                    $($field: unsafe { find($name)? },)*
                }
            };
        }
        Some(load! {
            display_get_dmabuf_formats = c"gdk_display_get_dmabuf_formats",
            formats_get_n_formats = c"gdk_dmabuf_formats_get_n_formats",
            formats_get_format = c"gdk_dmabuf_formats_get_format",
            builder_new = c"gdk_dmabuf_texture_builder_new",
            set_display = c"gdk_dmabuf_texture_builder_set_display",
            set_width = c"gdk_dmabuf_texture_builder_set_width",
            set_height = c"gdk_dmabuf_texture_builder_set_height",
            set_fourcc = c"gdk_dmabuf_texture_builder_set_fourcc",
            set_modifier = c"gdk_dmabuf_texture_builder_set_modifier",
            set_premultiplied = c"gdk_dmabuf_texture_builder_set_premultiplied",
            set_n_planes = c"gdk_dmabuf_texture_builder_set_n_planes",
            set_fd = c"gdk_dmabuf_texture_builder_set_fd",
            set_offset = c"gdk_dmabuf_texture_builder_set_offset",
            set_stride = c"gdk_dmabuf_texture_builder_set_stride",
            build = c"gdk_dmabuf_texture_builder_build",
        })
    })
    .as_ref()
}

/// The modifiers `display` imports `fourcc` dmabufs in, best first.
/// `None`: this GTK takes no dmabufs (older than 4.14).
pub fn modifiers(display: &gdk::Display, fourcc: u32) -> Option<Vec<u64>> {
    let api = api()?;
    let display: *mut gdk::ffi::GdkDisplay = display.to_glib_none().0;
    // SAFETY: GTK functions on a live display; the formats belong to it
    // (transfer none) and outlive this call.
    unsafe {
        let formats = (api.display_get_dmabuf_formats)(display.cast());
        if formats.is_null() {
            return Some(Vec::new());
        }
        let count = (api.formats_get_n_formats)(formats);
        let mut modifiers = Vec::new();
        for index in 0..count {
            let (mut format, mut modifier) = (0u32, 0u64);
            (api.formats_get_format)(formats, index, &mut format, &mut modifier);
            if format == fourcc {
                modifiers.push(modifier);
            }
        }
        Some(modifiers)
    }
}

/// `frame` as a texture GTK composites with no copy. The image goes back
/// to Sugarloaf's rotation when GTK lets go of the texture; when GTK
/// refuses the frame, right away.
pub fn texture(
    display: &gdk::Display,
    frame: sugarloaf::DmabufFrame,
) -> Result<gdk::Texture, String> {
    let api = api().ok_or("GTK is older than 4.14: no dmabuf textures")?;
    let (width, height, fourcc, modifier) =
        (frame.width, frame.height, frame.fourcc, frame.modifier);
    let (planes, hold) = frame.into_parts();
    let display: *mut gdk::ffi::GdkDisplay = display.to_glib_none().0;
    // SAFETY: GTK functions on a builder this owns until the unref; the
    // fds stay open until the release function, which owns them.
    unsafe {
        let builder = (api.builder_new)();
        (api.set_display)(builder, display.cast());
        (api.set_width)(builder, width);
        (api.set_height)(builder, height);
        (api.set_fourcc)(builder, fourcc);
        (api.set_modifier)(builder, modifier);
        (api.set_premultiplied)(builder, glib::ffi::GTRUE);
        (api.set_n_planes)(builder, planes.len() as c_uint);
        for (index, plane) in planes.iter().enumerate() {
            let index = index as c_uint;
            (api.set_fd)(builder, index, plane.fd.as_raw_fd());
            (api.set_offset)(builder, index, plane.offset);
            (api.set_stride)(builder, index, plane.stride);
        }

        // GTK calls the release function only for a texture it made: on
        // a refusal the planes and the image are taken back here, and the
        // emptied box is left behind (GTK may still hold the pointer).
        let kept: Kept = Arc::new(Mutex::new(Some((planes, hold))));
        let data = Box::into_raw(Box::new(kept.clone()));

        let mut error = std::ptr::null_mut();
        // SAFETY: the planes describe a complete image the GPU is done
        // with, and nothing draws into it until `hold` drops.
        let texture = (api.build)(builder, Some(release), data.cast(), &mut error);
        glib::gobject_ffi::g_object_unref(builder.cast());
        if !texture.is_null() {
            return Ok(from_glib_full(texture.cast::<gdk::ffi::GdkTexture>()));
        }
        drop(kept.lock().ok().and_then(|mut kept| kept.take()));
        Err(if error.is_null() {
            String::from("no texture, no error")
        } else {
            from_glib_full::<_, glib::Error>(error).to_string()
        })
    }
}

/// A frame's fds and image, until GTK or a refusal lets go of them.
type Kept = Arc<Mutex<Option<(Vec<sugarloaf::DmabufPlane>, sugarloaf::DmabufHold)>>>;

/// GTK's release function: lets go of the frame [`texture`] gave it.
unsafe extern "C" fn release(data: Ptr) {
    // SAFETY: the box `texture` leaked for GTK, which calls this once.
    let kept = unsafe { Box::from_raw(data.cast::<Kept>()) };
    drop(kept.lock().ok().and_then(|mut kept| kept.take()));
}
