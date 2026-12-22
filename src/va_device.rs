// Prefer VA-API decoders that run on the same GPU as the GTK GL context.
//
// The va plugin registers one set of decoders per DRM render node. The first
// node gets the plain names (vah264dec), the others get names like
// varenderD129h264dec and a rank one lower. On a machine with two GPUs the
// first node therefore always wins, even when GTK renders on the other one.
// Frames then cannot be shared as DMABuf and get mapped through the CPU on
// their way to GL, which is slow and fails on some drivers ("Failed to upload
// buffer"). Raising decoders on the GL device to PRIMARY + 1 and lowering
// those on other GPUs to MARGINAL makes decodebin3 pick a decoder on the GL
// device first, then a software decoder.
//
// EGL and the GDK EGL getters are reached through extern blocks, so this adds
// no crates: libgtk-4 is already linked, and libEGL is linked here.

extern crate gstreamer as gst;
extern crate gtk4 as gtk;

use gst::prelude::*;
use gtk::gdk;
use gtk::prelude::*;

lazy_static! {
    static ref CAT: gst::DebugCategory =
        gst::DebugCategory::new("glide", gst::DebugColorFlags::empty(), Some("Glide video player"));
}

pub fn prefer_va_decoders_on_gl_device(gl_context: &gdk::GLContext) {
    let Some(display) = DrawContextExt::display(gl_context) else {
        return;
    };
    let Some(gl_node) = gl_render_node(&display) else {
        gst::info!(CAT, "GL render node unknown, keeping VA decoder ranks");
        return;
    };
    gst::info!(CAT, "GL renders on {}", gl_node);

    for factory in gst::ElementFactory::factories_with_type(gst::ElementFactoryType::DECODER, gst::Rank::NONE) {
        if factory.plugin_name().as_deref() != Some("va") {
            continue;
        }
        // Creating the element does not open the device; device-path is a
        // per-class value.
        let Ok(element) = factory.create().build() else {
            continue;
        };
        if element.find_property("device-path").is_none() {
            continue;
        }
        let device_path = element.property::<Option<String>>("device-path");
        if device_path.as_deref() == Some(gl_node.as_str()) {
            // Decoders on any node but the first are registered one rank
            // lower (PRIMARY for H.264), which ties with avdec_h264, and the
            // tie goes to avdec_h264 by name. Give them the first node's rank.
            if factory.rank() < gst::Rank::PRIMARY + 1 {
                gst::info!(CAT, "Raising rank of {} on {} to primary+1", factory.name(), gl_node);
                factory.set_rank(gst::Rank::PRIMARY + 1);
            }
            continue;
        }
        gst::info!(
            CAT,
            "Lowering rank of {} on {} to marginal",
            factory.name(),
            device_path.as_deref().unwrap_or("unknown device")
        );
        factory.set_rank(gst::Rank::MARGINAL);
    }
}

#[cfg(any(feature = "wayland", feature = "x11egl"))]
mod egl {
    use std::ffi::{c_char, c_void};

    pub const EXTENSIONS: i32 = 0x3055;
    pub const DEVICE_EXT: i32 = 0x322C;
    pub const DRM_RENDER_NODE_FILE_EXT: i32 = 0x3377;

    // Prototypes from the EGL_EXT_device_query spec.
    pub type QueryDisplayAttribExt = unsafe extern "C" fn(*mut c_void, i32, *mut isize) -> u32;
    pub type QueryDeviceStringExt = unsafe extern "C" fn(*mut c_void, i32) -> *const c_char;

    #[link(name = "EGL")]
    extern "C" {
        pub fn eglGetProcAddress(procname: *const c_char) -> *mut c_void;
        pub fn eglQueryString(display: *mut c_void, name: i32) -> *const c_char;
    }
}

#[cfg(feature = "wayland")]
extern "C" {
    fn gdk_wayland_display_get_egl_display(display: *mut gdk::ffi::GdkDisplay) -> *mut std::ffi::c_void;
}

#[cfg(feature = "x11egl")]
extern "C" {
    fn gdk_x11_display_get_egl_display(display: *mut gdk::ffi::GdkDisplay) -> *mut std::ffi::c_void;
}

// GTK's EGLDisplay, or None when GDK uses another backend or GLX.
#[cfg(any(feature = "wayland", feature = "x11egl"))]
fn egl_display(display: &gdk::Display) -> Option<*mut std::ffi::c_void> {
    use gtk::glib::translate::ToGlibPtr;

    let display_ptr: *mut gdk::ffi::GdkDisplay = display.to_glib_none().0;
    // SAFETY: display_ptr is a live GdkDisplay of the type matched on.
    let egl_display = match display.type_().name() {
        #[cfg(feature = "wayland")]
        "GdkWaylandDisplay" => unsafe { gdk_wayland_display_get_egl_display(display_ptr) },
        #[cfg(feature = "x11egl")]
        "GdkX11Display" => unsafe { gdk_x11_display_get_egl_display(display_ptr) },
        _ => return None,
    };
    (!egl_display.is_null()).then_some(egl_display)
}

// Ask EGL which DRM render node (e.g. /dev/dri/renderD129) backs GTK's
// EGLDisplay. Needs EGL_EXT_device_query and EGL_EXT_device_drm_render_node.
#[cfg(any(feature = "wayland", feature = "x11egl"))]
fn gl_render_node(display: &gdk::Display) -> Option<String> {
    use std::ffi::{c_char, c_void, CStr};

    let egl_display = egl_display(display)?;

    let has_extension = |list: *const c_char, name: &str| {
        // SAFETY: list is NULL or a NUL-terminated string owned by EGL.
        !list.is_null()
            && unsafe { CStr::from_ptr(list) }
                .to_string_lossy()
                .split(' ')
                .any(|e| e == name)
    };

    // eglGetProcAddress may hand out stubs for unsupported extensions, so
    // check the extension strings before calling anything.
    // SAFETY: EGL_NO_DISPLAY (NULL) with EGL_EXTENSIONS queries the client
    // extensions.
    let client_extensions = unsafe { egl::eglQueryString(std::ptr::null_mut(), egl::EXTENSIONS) };
    if !has_extension(client_extensions, "EGL_EXT_device_query")
        && !has_extension(client_extensions, "EGL_EXT_device_base")
    {
        return None;
    }

    let proc_address = |name: &CStr| {
        // SAFETY: name is NUL-terminated.
        let address = unsafe { egl::eglGetProcAddress(name.as_ptr()) };
        (!address.is_null()).then_some(address)
    };
    // SAFETY: both pointers come from eglGetProcAddress for the functions
    // named, and are cast to their prototypes.
    let (query_display_attrib, query_device_string) = unsafe {
        (
            std::mem::transmute::<*mut c_void, egl::QueryDisplayAttribExt>(proc_address(c"eglQueryDisplayAttribEXT")?),
            std::mem::transmute::<*mut c_void, egl::QueryDeviceStringExt>(proc_address(c"eglQueryDeviceStringEXT")?),
        )
    };

    let mut device: isize = 0;
    // SAFETY: egl_display is GTK's initialized EGLDisplay; device is a valid
    // out pointer.
    if unsafe { query_display_attrib(egl_display, egl::DEVICE_EXT, &mut device) } == 0 || device == 0 {
        return None;
    }
    let device = device as *mut c_void;

    // SAFETY: device is a valid EGLDeviceEXT.
    let device_extensions = unsafe { query_device_string(device, egl::EXTENSIONS) };
    if !has_extension(device_extensions, "EGL_EXT_device_drm_render_node") {
        return None;
    }
    // SAFETY: as above; the result is NULL or a string owned by EGL.
    let node = unsafe { query_device_string(device, egl::DRM_RENDER_NODE_FILE_EXT) };
    (!node.is_null()).then(|| unsafe { CStr::from_ptr(node) }.to_string_lossy().into_owned())
}

#[cfg(not(any(feature = "wayland", feature = "x11egl")))]
fn gl_render_node(_display: &gdk::Display) -> Option<String> {
    None
}
