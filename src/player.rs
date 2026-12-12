use eframe::egui::{Color32, ColorImage};
use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    ptr,
};

const DEFAULT_SOURCE_SIZE: [f64; 2] = [1280.0, 720.0];
const MAX_RENDER_SIZE: [usize; 2] = [3840, 2160];
const API_TYPE: c_int = 1;
const BLOCK_FOR_TARGET_TIME: c_int = 12;
const SW_SIZE: c_int = 17;
const SW_FORMAT: c_int = 18;
const SW_STRIDE: c_int = 19;
const SW_POINTER: c_int = 20;
const FORMAT_DOUBLE: c_int = 5;
const END_FILE: c_int = 7;
const FILE_LOADED: c_int = 8;
const VIDEO_RECONFIG: c_int = 17;
const END_FILE_ERROR: c_int = 4;
const FORMAT_FLAG: c_int = 3;

#[repr(C)]
struct RenderParam {
    kind: c_int,
    data: *mut c_void,
}

impl RenderParam {
    fn new<T>(kind: c_int, value: *const T) -> Self {
        Self {
            kind,
            data: value.cast_mut().cast(),
        }
    }

    fn end() -> Self {
        Self {
            kind: 0,
            data: ptr::null_mut(),
        }
    }
}

#[repr(C)]
struct MpvEvent {
    id: c_int,
    error: c_int,
    userdata: u64,
    data: *const c_void,
}

#[repr(C)]
struct EndFile {
    reason: c_int,
    error: c_int,
}

#[link(name = "mpv")]
unsafe extern "C" {
    fn mpv_create() -> *mut c_void;
    fn mpv_initialize(handle: *mut c_void) -> c_int;
    fn mpv_terminate_destroy(handle: *mut c_void);
    fn mpv_error_string(error: c_int) -> *const c_char;
    fn mpv_get_property_string(handle: *mut c_void, name: *const c_char) -> *mut c_char;
    fn mpv_free(data: *mut c_void);
    fn mpv_set_option_string(
        handle: *mut c_void,
        name: *const c_char,
        value: *const c_char,
    ) -> c_int;
    fn mpv_command_async(handle: *mut c_void, userdata: u64, args: *const *const c_char) -> c_int;
    fn mpv_wait_event(handle: *mut c_void, timeout: f64) -> *const MpvEvent;
    fn mpv_get_property(
        handle: *mut c_void,
        name: *const c_char,
        format: c_int,
        value: *mut c_void,
    ) -> c_int;
    fn mpv_render_context_create(
        context: *mut *mut c_void,
        handle: *mut c_void,
        params: *mut RenderParam,
    ) -> c_int;
    fn mpv_render_context_update(context: *mut c_void) -> u64;
    fn mpv_render_context_render(context: *mut c_void, params: *mut RenderParam) -> c_int;
    fn mpv_render_context_free(context: *mut c_void);
}

pub struct Player {
    handle: *mut c_void,
    render: *mut c_void,
    pixels: Vec<u32>,
    render_size: [usize; 2],
    source_size: [f64; 2],
    pub quality: Option<u16>,
    pub available_qualities: Vec<u16>,
    pub paused: bool,
    pub finished: bool,
    pub ended: bool,
}

impl Player {
    pub fn new() -> Result<Self, String> {
        // All calls and destruction stay on the GUI thread. The render context
        // is initialized before loading media and freed before its handle.
        unsafe {
            let handle = mpv_create();
            if handle.is_null() {
                return Err("mpv를 초기화할 수 없습니다.".into());
            }
            let mut player = Self {
                handle,
                render: ptr::null_mut(),
                pixels: Vec::new(),
                render_size: [0, 0],
                source_size: DEFAULT_SOURCE_SIZE,
                quality: None,
                available_qualities: Vec::new(),
                paused: false,
                finished: false,
                ended: false,
            };
            for (name, value) in [
                (c"vo", c"libmpv"),
                (c"idle", c"yes"),
                (c"config", c"no"),
                (c"ytdl", c"yes"),
                (
                    c"ytdl-raw-options",
                    c"ignore-config=,no-playlist=,socket-timeout=12,format-sort=res:2160",
                ),
                (c"vd-lavc-threads", c"6"),
                (c"cache-secs", c"12"),
                (c"demuxer-max-bytes", c"32MiB"),
                (c"demuxer-max-back-bytes", c"8MiB"),
            ] {
                check(mpv_set_option_string(handle, name.as_ptr(), value.as_ptr()))?;
            }
            check(mpv_initialize(handle))?;
            let mut parameters = [
                RenderParam::new(API_TYPE, c"sw".as_ptr()),
                RenderParam::end(),
            ];
            check(mpv_render_context_create(
                &mut player.render,
                handle,
                parameters.as_mut_ptr(),
            ))?;
            Ok(player)
        }
    }

    fn command(&self, arguments: &[&CStr]) -> Result<(), String> {
        let args: Vec<_> = arguments
            .iter()
            .map(|arg| arg.as_ptr())
            .chain([ptr::null()])
            .collect();
        // mpv copies command arguments before returning.
        check(unsafe { mpv_command_async(self.handle, 0, args.as_ptr()) })
    }

    pub fn load(
        &mut self,
        video_id: &str,
        start: Option<f64>,
        same_video: bool,
    ) -> Result<(), String> {
        let quality = if same_video { self.quality } else { None };
        self.load_with_quality(video_id, start, quality, false)?;
        self.quality = quality;
        if !same_video {
            self.available_qualities.clear();
        }
        Ok(())
    }

    pub fn change_quality(
        &mut self,
        video_id: &str,
        start: Option<f64>,
        quality: Option<u16>,
    ) -> Result<(), String> {
        if !self.finished {
            self.load_with_quality(video_id, start, quality, self.paused)?;
        }
        self.quality = quality;
        Ok(())
    }

    fn load_with_quality(
        &mut self,
        video_id: &str,
        start: Option<f64>,
        quality: Option<u16>,
        paused: bool,
    ) -> Result<(), String> {
        let url = CString::new(video_url(video_id)).map_err(|error| error.to_string())?;
        let format = match quality {
            Some(height) => format!(
                "bv[height={height}]+ba/b[height={height}]/bv[height<={height}]+ba/b[height<={height}]/w"
            ),
            // Prefer a single stream at 720p or better in automatic mode.
            None => {
                "b[height>=720][height<=1080]/bv*[height<=1080]+ba/b[height<=1080]/bv*+ba/b".into()
            }
        };
        let pause = if paused { "yes" } else { "no" };
        let mut options = format!("ytdl-format={format},pause={pause}");
        if let Some(seconds) = start.filter(|seconds| seconds.is_finite() && *seconds > 0.0) {
            options.push_str(&format!(",start={seconds:.3},hr-seek=yes"));
        }
        let options = CString::new(options).map_err(|error| error.to_string())?;

        let _ = self.poll();
        self.command(&[c"loadfile", &url, c"replace", c"-1", &options])?;
        self.command(&[c"set", c"pause", if paused { c"yes" } else { c"no" }])?;
        self.render_size = [0, 0];
        self.source_size = DEFAULT_SOURCE_SIZE;
        self.paused = paused;
        self.finished = false;
        self.ended = false;
        Ok(())
    }

    pub fn position_for(&self, video_id: &str) -> Option<f64> {
        if self.string(c"path").as_deref() == Some(video_url(video_id).as_str())
            && self.flag(c"seekable")
            && !self.flag(c"seeking")
        {
            self.number(c"time-pos")
        } else {
            None
        }
    }

    fn string(&self, name: &CStr) -> Option<String> {
        let value = unsafe { mpv_get_property_string(self.handle, name.as_ptr()) };
        if value.is_null() {
            return None;
        }
        // mpv owns the allocation until it is released with mpv_free.
        unsafe {
            let string = CStr::from_ptr(value).to_string_lossy().into_owned();
            mpv_free(value.cast());
            Some(string)
        }
    }

    fn flag(&self, name: &CStr) -> bool {
        let mut value: c_int = 0;
        let result = unsafe {
            mpv_get_property(
                self.handle,
                name.as_ptr(),
                FORMAT_FLAG,
                (&mut value as *mut c_int).cast(),
            )
        };
        result >= 0 && value != 0
    }

    fn finish(&mut self) {
        self.finished = true;
        self.render_size = [0, 0];
        self.pixels = Vec::new();
    }

    pub fn toggle_pause(&mut self) {
        let value = if self.paused { c"no" } else { c"yes" };
        if self.command(&[c"set", c"pause", value]).is_ok() {
            self.paused = !self.paused;
        }
    }

    pub fn seek(&self, seconds: f64) {
        if let Ok(value) = CString::new(format!("{seconds:.2}")) {
            let _ = self.command(&[c"seek", &value, c"absolute"]);
        }
    }

    pub fn set_volume(&self, volume: u8) -> Result<(), String> {
        let value = CString::new(volume.min(100).to_string()).expect("integer contains no NUL");
        self.command(&[c"set", c"volume", &value])
    }

    pub fn seek_relative(&self, seconds: i64) -> bool {
        if self.finished || !self.flag(c"seekable") {
            return false;
        }
        let offset = CString::new(seconds.to_string()).expect("integer contains no NUL");
        self.command(&[c"seek", &offset, c"relative+exact"]).is_ok()
    }

    pub fn number(&self, name: &CStr) -> Option<f64> {
        let mut value = 0.0_f64;
        let result = unsafe {
            mpv_get_property(
                self.handle,
                name.as_ptr(),
                FORMAT_DOUBLE,
                (&mut value as *mut f64).cast(),
            )
        };
        (result >= 0 && value.is_finite()).then_some(value)
    }

    pub fn poll(&mut self) -> Result<(), String> {
        // The event and its payload remain valid until the next wait call.
        loop {
            let event = unsafe { &*mpv_wait_event(self.handle, 0.0) };
            if event.id == 0 {
                return Ok(());
            }
            if event.id == FILE_LOADED {
                self.update_available_qualities();
            }
            if event.id == VIDEO_RECONFIG {
                self.update_source_size();
            }
            if event.id == END_FILE && !event.data.is_null() {
                let end = unsafe { &*event.data.cast::<EndFile>() };
                if end.reason == END_FILE_ERROR {
                    self.finish();
                    return check(end.error);
                }
                if end.reason == 0 {
                    self.finish();
                    self.ended = true;
                }
            }
        }
    }

    fn update_available_qualities(&mut self) {
        // Reuse the format list from mpv's yt-dlp invocation for this video.
        let metadata = self
            .string(c"user-data/mpv/ytdl/json-subprocess-result/stdout")
            .and_then(|json| serde_json::from_str::<serde_json::Value>(&json).ok());
        let metadata = match metadata {
            // mpv can return strings in user-data as JSON-encoded values.
            Some(serde_json::Value::String(json)) => serde_json::from_str(&json).ok(),
            metadata => metadata,
        };
        let Some(metadata) = metadata else {
            return;
        };
        let Some(formats) = metadata["formats"].as_array() else {
            return;
        };
        let mut heights: Vec<_> = formats
            .iter()
            .filter(|format| {
                format["vcodec"]
                    .as_str()
                    .is_some_and(|codec| codec != "none")
                    && format["has_drm"] != true
                    && format["protocol"] != "mhtml"
            })
            .filter_map(|format| format["height"].as_u64())
            .filter(|height| (1..=2160).contains(height))
            .map(|height| height as u16)
            .collect();
        heights.sort_unstable();
        heights.dedup();
        self.available_qualities = heights;
    }

    fn update_source_size(&mut self) {
        if let (Some(width), Some(height)) = (self.number(c"dwidth"), self.number(c"dheight"))
            && width > 0.0
            && height > 0.0
        {
            self.source_size = [width, height];
        }
    }

    pub fn frame(&mut self, target: [usize; 2]) -> Result<Option<ColorImage>, String> {
        let target = std::array::from_fn::<_, 2, _>(|i| target[i].min(MAX_RENDER_SIZE[i]));
        let scale = (target[0] as f64 / self.source_size[0])
            .min(target[1] as f64 / self.source_size[1])
            .min(1.0);
        let render_size = self
            .source_size
            .map(|edge| (edge * scale).round().max(1.0) as usize);
        let new_frame = unsafe { mpv_render_context_update(self.render) } & 1 != 0;
        if !new_frame && (self.render_size == [0, 0] || render_size == self.render_size) {
            return Ok(None);
        }
        if render_size != self.render_size {
            self.render_size = render_size;
            let pixel_count = render_size.iter().product();
            self.pixels.resize(pixel_count, 0);
            if self.pixels.capacity() > pixel_count * 2 {
                self.pixels.shrink_to_fit();
            }
        }
        let size = self.render_size.map(|edge| edge as c_int);
        let stride = self.render_size[0] * size_of::<u32>();
        let no_wait: c_int = 0;
        let mut parameters = [
            RenderParam::new(SW_SIZE, size.as_ptr()),
            RenderParam::new(SW_FORMAT, c"rgb0".as_ptr()),
            RenderParam::new(SW_STRIDE, &stride),
            RenderParam::new(SW_POINTER, self.pixels.as_mut_ptr()),
            RenderParam::new(BLOCK_FOR_TARGET_TIME, &no_wait),
            RenderParam::end(),
        ];
        // The u32 buffer provides the required pixel alignment and contains
        // stride * height bytes for mpv to write during this call.
        check(unsafe { mpv_render_context_render(self.render, parameters.as_mut_ptr()) })?;
        let pixels = self
            .pixels
            .iter()
            .map(|pixel| {
                let [r, g, b, _] = pixel.to_ne_bytes();
                Color32::from_rgb(r, g, b)
            })
            .collect();
        Ok(Some(ColorImage::new(self.render_size, pixels)))
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        unsafe {
            if !self.render.is_null() {
                mpv_render_context_free(self.render);
            }
            mpv_terminate_destroy(self.handle);
        }
    }
}

pub(crate) fn video_url(id: &str) -> String {
    format!("https://www.youtube.com/watch?v={id}")
}

fn check(code: c_int) -> Result<(), String> {
    if code >= 0 {
        return Ok(());
    }
    let message = unsafe { CStr::from_ptr(mpv_error_string(code)) }.to_string_lossy();
    Err(message.into_owned())
}
