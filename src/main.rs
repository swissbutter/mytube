mod display_inhibit;
mod player;
mod thumbnails;
mod youtube;

use eframe::egui::{self, Color32, FontData, FontFamily, Key, RichText};
use player::Player;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    ffi::OsString,
    fs,
    os::unix::ffi::OsStringExt,
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc::{self, Receiver, Sender, TryRecvError},
    thread,
    time::{Duration, Instant},
};
use thumbnails::Thumbnails;
use youtube::{Catalog, Video};

#[derive(Clone, Serialize, Deserialize)]
struct Channel {
    url: String,
    #[serde(deserialize_with = "youtube::normalized_title")]
    title: String,
    #[serde(default)]
    videos: Vec<Video>,
    #[serde(skip)]
    live_checked: bool,
    #[serde(skip)]
    live_updated: Option<Instant>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    folder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    avatar: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    custom_title: Option<String>,
}

impl Channel {
    fn source_title(&self) -> &str {
        self.title
            .strip_suffix(" - 동영상")
            .or_else(|| self.title.strip_suffix(" - Videos"))
            .unwrap_or(&self.title)
    }

    fn display_title(&self) -> &str {
        self.custom_title
            .as_deref()
            .unwrap_or_else(|| self.source_title())
    }
}

#[derive(Default, Deserialize)]
struct Library {
    channels: Vec<Channel>,
    #[serde(default)]
    folders: Vec<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum LibraryFile {
    Current(Library),
    Legacy(Vec<Channel>),
}

struct LiveFetch {
    url: String,
    started_at: Instant,
    result: youtube::Broadcasts,
}

struct ArchiveFetch {
    url: String,
    receiver: Receiver<Result<Vec<Video>, String>>,
}

struct FolderEditor {
    original: Option<String>,
    name: String,
    error: String,
    focus: bool,
}

#[derive(Default)]
struct AddChannel {
    input: String,
    folder: Option<String>,
    error: String,
    focus: bool,
}

struct ChannelEditor {
    url: String,
    title: String,
    folder: Option<String>,
    confirming_delete: bool,
    error: String,
}

struct ChannelDrag(String);
struct FolderDrag(String);
struct PlaylistDrag(String);

struct ChannelDrop {
    source: String,
    before: bool,
}

enum FetchAction {
    Refresh,
    Play,
    Add(Option<String>),
}

struct FetchRequest {
    token: u64,
    url: String,
    action: FetchAction,
}

struct Fetch {
    request: FetchRequest,
    result: Result<Catalog, String>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct WatchHistory {
    positions: HashMap<String, f64>,
    position_order: VecDeque<String>,
    last_watched: HashMap<String, Video>,
}

impl WatchHistory {
    fn normalize_positions(&mut self) {
        let mut seen = HashSet::new();
        let mut order: VecDeque<_> = std::mem::take(&mut self.position_order)
            .into_iter()
            .rev()
            .filter(|id| self.positions.contains_key(id) && seen.insert(id.clone()))
            .collect();
        order.make_contiguous().reverse();

        let recent: HashSet<_> = self.last_watched.values().map(|video| &video.id).collect();
        let mut legacy: Vec<_> = self
            .positions
            .keys()
            .filter(|id| !seen.contains(*id))
            .collect();
        legacy.sort_unstable_by_key(|id| (recent.contains(*id), *id));
        self.position_order.extend(legacy.into_iter().cloned());
        self.position_order.append(&mut order);
        self.trim_positions();
    }

    fn trim_positions(&mut self) {
        while self.position_order.len() > MAX_RESUME_POSITIONS {
            if let Some(id) = self.position_order.pop_front() {
                self.positions.remove(&id);
            }
        }
        if self.positions.capacity() > MAX_RESUME_POSITIONS * 2 {
            self.positions.shrink_to_fit();
        }
        if self.position_order.capacity() > MAX_RESUME_POSITIONS * 2 {
            self.position_order.shrink_to_fit();
        }
    }

    fn remember_position(&mut self, id: &str, seconds: f64) -> bool {
        let changed = self.positions.get(id) != Some(&seconds);
        if changed {
            self.positions.insert(id.to_owned(), seconds);
        }
        if self
            .position_order
            .back()
            .is_some_and(|recent| recent == id)
        {
            return changed;
        }
        self.position_order.retain(|recent| recent != id);
        self.position_order.push_back(id.to_owned());
        self.trim_positions();
        true
    }

    fn forget_position(&mut self, id: &str) -> bool {
        if self.positions.remove(id).is_none() {
            return false;
        }
        self.position_order.retain(|recent| recent != id);
        true
    }

    fn start(&self, video: &Video) -> Option<f64> {
        if video.live {
            return None;
        }
        self.positions.get(&video.id).copied().filter(|seconds| {
            *seconds > 0.0
                && video
                    .duration
                    .is_none_or(|duration| *seconds < duration as f64)
        })
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct PlaylistEntry {
    video: Video,
    channel_url: String,
    channel_title: String,
}

struct PlaylistPlayback {
    video_id: String,
    removed_at: Option<usize>,
}

enum PlaylistAction {
    Play(usize),
    Move { from: usize, to: usize },
    Remove(usize),
}

#[derive(Clone, Copy)]
enum LibraryTransferKind {
    Import,
    Export,
}

enum LibraryTransfer {
    Imported(Library),
    Exported,
}

type LibraryTransferResult = Result<Option<LibraryTransfer>, String>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum VideoView {
    Normal,
    Window,
    Fullscreen,
}

impl VideoView {
    fn next(self) -> Self {
        match self {
            Self::Normal => Self::Window,
            Self::Window => Self::Fullscreen,
            Self::Fullscreen => Self::Normal,
        }
    }
}

struct MyTube {
    channels: Vec<Channel>,
    folders: Vec<String>,
    folder_editor: Option<FolderEditor>,
    folder_tab: Option<String>,
    selected: usize,
    page: usize,
    last_fetch: Instant,
    add_channel: Option<AddChannel>,
    channel_editor: Option<ChannelEditor>,
    library_transfer: Option<Receiver<LibraryTransferResult>>,
    library_dialog_open: bool,
    playlist: Vec<PlaylistEntry>,
    show_playlist: bool,
    show_archive: bool,
    archives: HashMap<String, Result<Vec<Video>, String>>,
    archive_fetch: Option<ArchiveFetch>,
    playlist_playback: Option<PlaylistPlayback>,
    notice: String,
    notice_at: Instant,
    pending_url: Option<String>,
    token: u64,
    fetch_active: bool,
    fetch_queue: VecDeque<FetchRequest>,
    sender: Sender<Fetch>,
    receiver: Receiver<Fetch>,
    live_sender: Sender<LiveFetch>,
    live_receiver: Receiver<LiveFetch>,
    live_busy: bool,
    player: Option<Player>,
    video: Option<Video>,
    playing_channel: Option<String>,
    started_live: bool,
    history: WatchHistory,
    history_dirty: bool,
    last_checkpoint: Instant,
    frame: Option<egui::TextureHandle>,
    video_render_target: [usize; 2],
    thumbnails: Thumbnails,
    seek_preview: Option<f64>,
    controls_activity: Instant,
    video_view: VideoView,
    display_inhibit: Option<display_inhibit::DisplayInhibit>,
    fullscreen_pointer_activity: Instant,
    video_list_open: bool,
    pending_video_click: Option<(f64, egui::Pos2)>,
    config: PathBuf,
}

fn config_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("mytube/channels.json")
}

fn load(path: &Path) -> Result<Library, String> {
    match fs::read(path) {
        Ok(bytes) => decode_library(&bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Library::default()),
        Err(error) => Err(error.to_string()),
    }
}

fn decode_library(bytes: &[u8]) -> Result<Library, String> {
    let mut library = match serde_json::from_slice(bytes).map_err(|error| error.to_string())? {
        LibraryFile::Current(library) => library,
        LibraryFile::Legacy(channels) => Library {
            channels,
            folders: Vec::new(),
        },
    };
    for channel in &mut library.channels {
        channel.videos.retain(|video| !video.live);
        if channel
            .folder
            .as_ref()
            .is_some_and(|folder| !library.folders.contains(folder))
        {
            channel.folder = None;
        }
    }
    Ok(library)
}

fn pick_library_file(kind: LibraryTransferKind) -> Result<Option<PathBuf>, String> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let suggested = home.join("mytube-channels.json");
    let mut dialog = Command::new("kdialog");
    match kind {
        LibraryTransferKind::Import => {
            dialog
                .args(["--title", "채널 JSON 불러오기", "--getopenfilename"])
                .arg(&home);
        }
        LibraryTransferKind::Export => {
            dialog
                .args(["--title", "채널 JSON 내보내기", "--getsavefilename"])
                .arg(&suggested);
        }
    }
    dialog.arg("JSON 파일 (*.json)");
    let output = match dialog.output() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut dialog = Command::new("zenity");
            dialog.args(["--file-selection", "--file-filter=JSON 파일 | *.json"]);
            match kind {
                LibraryTransferKind::Import => {
                    dialog.arg("--title=채널 JSON 불러오기");
                }
                LibraryTransferKind::Export => {
                    let mut filename = OsString::from("--filename=");
                    filename.push(&suggested);
                    dialog
                        .args(["--title=채널 JSON 내보내기", "--save"])
                        .arg(filename);
                }
            }
            dialog.output()
        }
        output => output,
    }
    .map_err(|error| format!("파일 선택 창을 열지 못했습니다. {error}"))?;

    if output.status.code() == Some(1) {
        return Ok(None);
    }
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "파일 선택 창을 사용할 수 없습니다. {}",
            message.trim()
        ));
    }
    let bytes = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
    if bytes.is_empty() {
        return Ok(None);
    }
    Ok(Some(PathBuf::from(OsString::from_vec(bytes.to_vec()))))
}

fn transfer_library_file(kind: LibraryTransferKind, library: Library) -> LibraryTransferResult {
    let Some(path) = pick_library_file(kind)? else {
        return Ok(None);
    };
    match kind {
        LibraryTransferKind::Import => {
            let bytes =
                fs::read(path).map_err(|error| format!("채널 파일을 읽지 못했습니다. {error}"))?;
            let mut imported = decode_library(&bytes)
                .map_err(|error| format!("채널 JSON을 읽지 못했습니다. {error}"))?;
            for channel in &mut imported.channels {
                channel.url = youtube::channel_url(&channel.url).map_err(|_| {
                    format!(
                        "‘{}’ 채널의 YouTube 주소가 올바르지 않습니다.",
                        channel.display_title()
                    )
                })?;
                channel.videos.clear();
            }
            Ok(Some(LibraryTransfer::Imported(imported)))
        }
        LibraryTransferKind::Export => {
            save(&path, &library.channels, &library.folders)
                .map_err(|error| format!("채널 JSON을 저장하지 못했습니다. {error}"))?;
            Ok(Some(LibraryTransfer::Exported))
        }
    }
}

fn save(
    path: &Path,
    channels: &[Channel],
    folders: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    #[derive(Serialize)]
    struct SavedLibrary<'a> {
        channels: &'a [Channel],
        folders: &'a [String],
    }
    write_json(path, &SavedLibrary { channels, folders })
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(value)?;
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(&temporary, bytes)?;
    fs::rename(temporary, path)?;
    Ok(())
}

impl MyTube {
    fn new(ctx: &egui::Context) -> Self {
        let mut fonts = egui::FontDefinitions::default();
        if let Ok(output) = Command::new("fc-match")
            .args(["-f", "%{file}", "sans:lang=ko"])
            .output()
            && let Ok(path) = std::str::from_utf8(&output.stdout)
            && let Ok(data) = fs::read(path)
        {
            fonts
                .font_data
                .insert("korean".into(), FontData::from_owned(data).into());
            fonts
                .families
                .entry(FontFamily::Proportional)
                .or_default()
                .push("korean".into());
        }
        ctx.set_fonts(fonts);
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = BACKGROUND;
        visuals.window_fill = SURFACE;
        visuals.extreme_bg_color = BACKGROUND;
        visuals.override_text_color = Some(TEXT);
        visuals.widgets.noninteractive.bg_stroke.color = DIVIDER;
        visuals.selection.bg_fill = SELECTED;
        visuals.selection.stroke.color = ACCENT;
        visuals.widgets.inactive.weak_bg_fill = SURFACE;
        visuals.widgets.hovered.weak_bg_fill = HOVER;
        visuals.widgets.active.weak_bg_fill = SELECTED;
        for widget in [
            &mut visuals.widgets.noninteractive,
            &mut visuals.widgets.inactive,
            &mut visuals.widgets.hovered,
            &mut visuals.widgets.active,
            &mut visuals.widgets.open,
        ] {
            widget.corner_radius = CORNER_RADIUS.into();
        }
        visuals.window_corner_radius = CORNER_RADIUS.into();
        visuals.menu_corner_radius = CORNER_RADIUS.into();
        ctx.set_visuals(visuals);
        ctx.style_mut(|style| {
            style.spacing.item_spacing = egui::vec2(8.0, 6.0);
            style.spacing.button_padding = egui::vec2(10.0, 4.0);
            style.spacing.interact_size.y = 26.0;
            style.spacing.text_edit_width = 240.0;
        });

        let config = config_path();
        let mut history: WatchHistory = fs::read(config.with_file_name("watch-history.json"))
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default();
        let history_size = history.positions.len();
        history.normalize_positions();
        let playlist = fs::read(config.with_file_name("playlist.json"))
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default();
        let (library, notice) = match load(&config) {
            Ok(channels) => (channels, String::new()),
            Err(error) => (
                Library::default(),
                format!("저장된 채널을 읽지 못했습니다. {error}"),
            ),
        };
        let (sender, receiver) = mpsc::channel();
        let (live_sender, live_receiver) = mpsc::channel();
        let mut app = Self {
            channels: library.channels,
            folders: library.folders,
            folder_editor: None,
            folder_tab: None,
            selected: 0,
            page: 0,
            last_fetch: Instant::now(),
            add_channel: None,
            channel_editor: None,
            library_transfer: None,
            library_dialog_open: false,
            playlist,
            show_playlist: false,
            show_archive: false,
            archives: HashMap::new(),
            archive_fetch: None,
            playlist_playback: None,
            notice,
            notice_at: Instant::now(),
            pending_url: None,
            token: 0,
            fetch_active: false,
            fetch_queue: VecDeque::new(),
            sender,
            receiver,
            live_sender,
            live_receiver,
            live_busy: false,
            player: None,
            video: None,
            playing_channel: None,
            started_live: false,
            history_dirty: history.positions.len() != history_size,
            history,
            last_checkpoint: Instant::now(),
            frame: None,
            video_render_target: [1024, 576],
            thumbnails: Thumbnails::default(),
            seek_preview: None,
            controls_activity: Instant::now(),
            video_view: VideoView::Normal,
            display_inhibit: None,
            fullscreen_pointer_activity: Instant::now(),
            video_list_open: true,
            pending_video_click: None,
            config,
        };
        if let Some(channel) = app.channels.first() {
            app.fetch(ctx, channel.url.clone(), FetchAction::Refresh);
        }
        app
    }

    fn select(&mut self, index: usize) {
        if self.selected != index {
            self.page = 0;
            self.selected = index;
        }
    }

    fn fetch(&mut self, ctx: &egui::Context, url: String, action: FetchAction) {
        self.last_fetch = Instant::now();
        self.pending_url = Some(url.clone());
        self.token += 1;
        let adding = matches!(action, FetchAction::Add(_));
        self.fetch_queue.retain(|request| {
            matches!(request.action, FetchAction::Add(_)) && (!adding || request.url != url)
        });
        self.fetch_queue.push_back(FetchRequest {
            token: self.token,
            url,
            action,
        });
        self.start_next_fetch(ctx);
    }

    fn start_next_fetch(&mut self, ctx: &egui::Context) {
        if self.fetch_active {
            return;
        }
        while let Some(request) = self.fetch_queue.pop_front() {
            if request.token != self.token && !matches!(request.action, FetchAction::Add(_)) {
                continue;
            }
            self.fetch_active = true;
            let sender = self.sender.clone();
            let ctx = ctx.clone();
            thread::spawn(move || {
                let result = youtube::catalog(&request.url);
                let _ = sender.send(Fetch { request, result });
                ctx.request_repaint();
            });
            break;
        }
    }

    fn fetch_archive(&mut self, ctx: &egui::Context, url: String) {
        if self.archive_fetch.is_some() {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        self.archive_fetch = Some(ArchiveFetch {
            url: url.clone(),
            receiver,
        });
        let ctx = ctx.clone();
        thread::spawn(move || {
            let _ = sender.send(youtube::past_broadcasts(&url));
            ctx.request_repaint();
        });
    }

    fn poll_archive(&mut self) {
        let Some(fetch) = &self.archive_fetch else {
            return;
        };
        let url = fetch.url.clone();
        let result = match fetch.receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("라이브 목록을 가져오지 못했습니다.".to_owned()),
        };
        self.archive_fetch = None;
        if self.channels.iter().any(|channel| channel.url == url) {
            if let Err(error) = &result
                && self.archives.get(&url).is_some_and(Result::is_ok)
            {
                self.show_notice(error);
            } else {
                self.archives.insert(url, result);
            }
        }
    }

    fn switch(&mut self, ctx: &egui::Context, offset: isize) {
        let count = self.channels.len();
        if count == 0 {
            return;
        }
        let next = (self.selected as isize + offset).rem_euclid(count as isize) as usize;
        self.select(next);
        let channel = &self.channels[self.selected];
        let url = channel.url.clone();
        if let Some(video) = self
            .recent_video(channel)
            .or_else(|| channel.videos.first().cloned())
        {
            self.play(&video);
            self.fetch(ctx, url, FetchAction::Refresh);
        } else {
            self.stop();
            self.fetch(ctx, url, FetchAction::Play);
        }
    }

    fn recent_video(&self, channel: &Channel) -> Option<Video> {
        let video = self.history.last_watched.get(&channel.url)?;
        Some(
            channel
                .videos
                .iter()
                .find(|current| current.id == video.id)
                .unwrap_or(video)
                .clone(),
        )
    }

    fn remember_playback(&mut self) {
        self.last_checkpoint = Instant::now();
        if let (Some(video), Some(channel), Some(player)) =
            (&self.video, &self.playing_channel, &self.player)
            && !self.started_live
            && !video.live
        {
            if player.ended {
                self.history_dirty |= self.history.forget_position(&video.id);
            } else if let Some(position) = player.position_for(&video.id) {
                let seconds = (position.max(0.0) * 10.0).floor() / 10.0;
                self.history_dirty |= self.history.remember_position(&video.id, seconds);
                if self
                    .history
                    .last_watched
                    .get(channel)
                    .is_none_or(|watched| watched.id != video.id || watched.title != video.title)
                {
                    self.history
                        .last_watched
                        .insert(channel.clone(), video.clone());
                    self.history_dirty = true;
                }
            }
        }
        if self.history_dirty {
            match write_json(
                &self.config.with_file_name("watch-history.json"),
                &self.history,
            ) {
                Ok(()) => self.history_dirty = false,
                Err(error) => self.show_notice(format!("재생 위치를 저장하지 못했습니다. {error}")),
            }
        }
    }

    fn play(&mut self, video: &Video) {
        self.playlist_playback = None;
        let channel = self
            .channels
            .get(self.selected)
            .map(|channel| channel.url.clone());
        self.play_video(video, channel);
    }

    fn play_video(&mut self, video: &Video, channel: Option<String>) {
        self.remember_playback();
        self.started_live = video.live;
        let start = self.history.start(video);
        self.frame = None;
        self.seek_preview = None;
        self.pending_video_click = None;
        self.controls_activity = Instant::now();
        let same_video = self
            .video
            .as_ref()
            .is_some_and(|current| current.id == video.id);
        self.video = Some(video.clone());
        self.playing_channel = channel;
        let result = (|| {
            if self.player.is_none() {
                self.player = Some(Player::new()?);
            }
            self.player
                .as_mut()
                .unwrap()
                .load(&video.id, start, same_video)
        })();
        if let Err(error) = result {
            self.show_notice(format!("재생을 시작하지 못했습니다. {error}"));
            self.player = None;
            self.video = None;
        }
    }

    fn stop(&mut self) {
        self.playlist_playback = None;
        self.remember_playback();
        self.player = None;
        self.video = None;
        self.playing_channel = None;
        self.pending_video_click = None;
        self.frame = None;
        self.seek_preview = None;
    }

    fn play_playlist_from(&mut self, index: usize) {
        let Some(entry) = self.playlist.get(index).cloned() else {
            self.playlist_playback = None;
            return;
        };
        let video = self
            .channels
            .iter()
            .find(|channel| channel.url == entry.channel_url)
            .and_then(|channel| {
                channel
                    .videos
                    .iter()
                    .find(|video| video.id == entry.video.id)
            })
            .cloned()
            .unwrap_or(entry.video);
        self.play_video(&video, Some(entry.channel_url));
        self.playlist_playback = self.video.as_ref().map(|video| PlaylistPlayback {
            video_id: video.id.clone(),
            removed_at: None,
        });
    }

    fn advance_playlist(&mut self) {
        let Some(run) = self.playlist_playback.take() else {
            return;
        };
        let next = run.removed_at.or_else(|| {
            self.playlist
                .iter()
                .position(|entry| entry.video.id == run.video_id)
                .map(|index| index + 1)
        });
        if let Some(index) = next.filter(|index| *index < self.playlist.len()) {
            self.play_playlist_from(index);
        }
    }

    fn save_playlist(&mut self, playlist: Vec<PlaylistEntry>) -> bool {
        match write_json(&self.config.with_file_name("playlist.json"), &playlist) {
            Ok(()) => {
                self.playlist = playlist;
                true
            }
            Err(error) => {
                self.show_notice(format!("플레이리스트를 저장하지 못했습니다. {error}"));
                false
            }
        }
    }

    fn add_to_playlist(&mut self, entry: PlaylistEntry) {
        if self
            .playlist
            .iter()
            .any(|saved| saved.video.id == entry.video.id)
        {
            return;
        }
        let mut playlist = self.playlist.clone();
        playlist.push(entry);
        self.save_playlist(playlist);
    }

    fn remove_from_playlist(&mut self, index: usize) {
        let mut playlist = self.playlist.clone();
        let removed = playlist.remove(index);
        if self.save_playlist(playlist)
            && let Some(run) = &mut self.playlist_playback
        {
            if run.video_id == removed.video.id {
                run.removed_at = Some(index);
            } else if let Some(next) = &mut run.removed_at
                && index < *next
            {
                *next -= 1;
            }
        }
    }

    fn library_dialog(&mut self, ctx: &egui::Context) {
        if !self.library_dialog_open {
            return;
        }
        let mut close = false;
        let mut action = None;
        let ready = self.library_transfer.is_none();
        let response = channel_dialog("channel-library-json").show(ctx, |ui| {
            ui.set_width(320.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("채널 JSON").size(20.0).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    close = ui.button("×").on_hover_text("닫기").clicked();
                });
            });
            ui.add_space(10.0);
            ui.columns(2, |columns| {
                for (column, kind, title) in [
                    (0, LibraryTransferKind::Export, "내보내기"),
                    (1, LibraryTransferKind::Import, "불러오기"),
                ] {
                    let ui = &mut columns[column];
                    let button =
                        egui::Button::new(title).min_size(egui::vec2(ui.available_width(), 36.0));
                    if ui.add_enabled(ready, button).clicked() {
                        action = Some(kind);
                    }
                }
            });
        });
        self.library_dialog_open = !(close || action.is_some() || response.should_close());
        if let Some(kind) = action {
            self.start_library_transfer(kind, ctx);
        }
    }

    fn start_library_transfer(&mut self, kind: LibraryTransferKind, ctx: &egui::Context) {
        let library = match kind {
            LibraryTransferKind::Import => Library::default(),
            LibraryTransferKind::Export => {
                let mut channels = self.channels.clone();
                for channel in &mut channels {
                    channel.videos.clear();
                }
                Library {
                    channels,
                    folders: self.folders.clone(),
                }
            }
        };
        let (sender, receiver) = mpsc::channel();
        self.library_transfer = Some(receiver);
        let ctx = ctx.clone();
        thread::spawn(move || {
            let _ = sender.send(transfer_library_file(kind, library));
            ctx.request_repaint();
        });
    }

    fn poll_library_transfer(&mut self, ctx: &egui::Context) {
        let Some(receiver) = &self.library_transfer else {
            return;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("채널 파일 처리가 중단되었습니다.".into()),
        };
        self.library_transfer = None;
        match result {
            Ok(Some(LibraryTransfer::Imported(library))) => self.import_library(ctx, library),
            Ok(Some(LibraryTransfer::Exported)) => {
                self.show_notice("채널 목록을 JSON으로 내보냈습니다.")
            }
            Ok(None) => {}
            Err(error) => self.show_notice(error),
        }
    }

    fn import_library(&mut self, ctx: &egui::Context, incoming: Library) {
        let mut folders = self.folders.clone();
        for folder in incoming.folders {
            if !folders.contains(&folder) {
                folders.push(folder);
            }
        }
        let mut channels = self.channels.clone();
        let mut seen: HashSet<_> = channels.iter().map(|channel| channel.url.clone()).collect();
        let previous_count = channels.len();
        let incoming_count = incoming.channels.len();
        channels.extend(
            incoming
                .channels
                .into_iter()
                .filter(|channel| seen.insert(channel.url.clone())),
        );
        let added = channels.len() - previous_count;
        if self.save_library(channels, folders) {
            if previous_count == 0
                && let Some(channel) = self.channels.first()
            {
                self.folder_tab = None;
                self.fetch(ctx, channel.url.clone(), FetchAction::Refresh);
            }
            let mut message = format!("채널 {added}개를 불러왔습니다.");
            let duplicates = incoming_count - added;
            if duplicates > 0 {
                message.push_str(&format!(" 기존 채널 {duplicates}개는 유지했습니다."));
            }
            self.show_notice(message);
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        self.poll_library_transfer(ctx);
        self.poll_archive();
        while let Ok(Fetch {
            request: fetch,
            result,
        }) = self.receiver.try_recv()
        {
            self.fetch_active = false;
            let current = fetch.token == self.token;
            let index = self
                .channels
                .iter()
                .position(|channel| channel.url == fetch.url);
            if !current && (!matches!(fetch.action, FetchAction::Add(_)) || index.is_some()) {
                continue;
            }
            if current {
                self.pending_url = None;
            }
            match result {
                Ok(catalog) => {
                    let existing = index.map(|index| &self.channels[index]);
                    let folder = if let Some(channel) = existing {
                        channel.folder.clone()
                    } else if let FetchAction::Add(folder) = &fetch.action {
                        folder
                            .clone()
                            .filter(|folder| self.folders.contains(folder))
                    } else {
                        None
                    };
                    let channel = Channel {
                        url: fetch.url,
                        title: catalog.title,
                        videos: catalog.videos,
                        live_checked: catalog.live_checked,
                        avatar: catalog
                            .avatar
                            .or_else(|| existing.and_then(|channel| channel.avatar.clone())),
                        live_updated: Some(Instant::now()),
                        folder,
                        custom_title: existing.and_then(|channel| channel.custom_title.clone()),
                    };
                    if self.playing_channel.as_deref() == Some(&channel.url)
                        && let Some(active) = &mut self.video
                    {
                        if let Some(updated) =
                            channel.videos.iter().find(|video| video.id == active.id)
                        {
                            active.title.clone_from(&updated.title);
                            active.duration = updated.duration.or(active.duration);
                            active.live = updated.live;
                        } else if channel.live_checked {
                            active.live = false;
                        }
                    }
                    if let Some(index) = index {
                        self.channels[index] = channel;
                    } else {
                        if current {
                            self.select(self.channels.len());
                            self.folder_tab.clone_from(&channel.folder);
                        }
                        self.channels.push(channel);
                    }
                    if current
                        && matches!(fetch.action, FetchAction::Play)
                        && index == Some(self.selected)
                        && let Some(video) = self.channels[self.selected].videos.first().cloned()
                    {
                        self.play(&video);
                    }
                    if let Err(error) = save(&self.config, &self.channels, &self.folders) {
                        self.show_notice(format!("채널 저장에 실패했습니다. {error}"));
                    }
                }
                Err(error) => self.show_notice(error),
            }
        }
        self.start_next_fetch(ctx);
        if self.pending_url.is_none()
            && let Some(channel) = self.channels.get(self.selected)
        {
            let wait = LIVE_REFRESH.saturating_sub(self.last_fetch.elapsed());
            if wait.is_zero() {
                self.fetch(ctx, channel.url.clone(), FetchAction::Refresh);
            } else {
                ctx.request_repaint_after(wait);
            }
        }
        self.poll_sidebar_live(ctx);
        self.thumbnails.poll(ctx);
        let mut playlist_finished = false;
        let mut checkpoint = self.last_checkpoint.elapsed() >= WATCH_CHECKPOINT;
        if let Some(player) = &mut self.player
            && self.video.is_some()
        {
            let was_finished = player.finished;
            match player.poll().and_then(|()| {
                if player.finished {
                    Ok(None)
                } else {
                    player.frame(self.video_render_target)
                }
            }) {
                Ok(Some(image)) if !player.finished => {
                    if let Some(texture) = &mut self.frame {
                        texture.set(image, egui::TextureOptions::LINEAR);
                    } else {
                        self.frame =
                            Some(ctx.load_texture("video", image, egui::TextureOptions::LINEAR));
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    let message = format!("동영상을 재생하지 못했습니다. {error}");
                    if self.notice != message {
                        self.notice = message;
                        self.notice_at = Instant::now();
                    }
                }
            }
            let finished_now = !was_finished && player.finished;
            checkpoint |= finished_now;
            playlist_finished = finished_now && self.playlist_playback.is_some();
            if !player.finished {
                ctx.request_repaint_after(Duration::from_millis(16));
            }
        }
        if checkpoint {
            self.remember_playback();
        }
        if playlist_finished {
            self.advance_playlist();
            ctx.request_repaint();
        }
    }

    fn poll_sidebar_live(&mut self, ctx: &egui::Context) {
        let mut avatars_changed = false;
        while let Ok(fetch) = self.live_receiver.try_recv() {
            self.live_busy = false;
            if let Some(channel) = self
                .channels
                .iter_mut()
                .find(|channel| channel.url == fetch.url)
                && channel
                    .live_updated
                    .is_none_or(|updated| updated <= fetch.started_at)
            {
                channel.live_updated = Some(Instant::now());
                if let Some(avatar) = fetch.result.avatar
                    && channel.avatar.as_ref() != Some(&avatar)
                {
                    channel.avatar = Some(avatar);
                    avatars_changed = true;
                }
                channel.live_checked = fetch.result.checked;
                channel.videos.retain(|video| !video.live);
                youtube::merge_broadcasts(&mut channel.videos, fetch.result.videos);
                if channel.live_checked
                    && self.playing_channel.as_deref() == Some(&channel.url)
                    && let Some(active) = &mut self.video
                {
                    active.live = channel
                        .videos
                        .iter()
                        .any(|video| video.id == active.id && video.live);
                }
            }
        }
        if avatars_changed && let Err(error) = save(&self.config, &self.channels, &self.folders) {
            self.show_notice(format!("채널 정보를 저장하지 못했습니다. {error}"));
        }
        if self.live_busy {
            return;
        }
        let Some(channel) = self
            .channels
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != self.selected)
            .min_by_key(|(_, channel)| channel.live_updated)
            .map(|(_, channel)| channel)
        else {
            return;
        };
        if let Some(updated) = channel.live_updated {
            let wait = LIVE_REFRESH.saturating_sub(updated.elapsed());
            if !wait.is_zero() {
                ctx.request_repaint_after(wait);
                return;
            }
        }
        self.live_busy = true;
        let url = channel.url.clone();
        let needs_avatar = channel.avatar.is_none();
        let sender = self.live_sender.clone();
        let ctx = ctx.clone();
        let started_at = Instant::now();
        thread::spawn(move || {
            let mut result = youtube::broadcasts(&url);
            if result.avatar.is_none() && needs_avatar {
                result.avatar = youtube::avatar(&url);
            }
            let _ = sender.send(LiveFetch {
                url,
                started_at,
                result,
            });
            ctx.request_repaint();
        });
    }

    fn show_notice(&mut self, message: impl Into<String>) {
        self.notice = message.into();
        self.notice_at = Instant::now();
    }

    fn notice_overlay(&self, ctx: &egui::Context) {
        let remaining = Duration::from_secs(4).saturating_sub(self.notice_at.elapsed());
        if self.notice.is_empty() || remaining.is_zero() {
            return;
        }

        ctx.request_repaint_after(remaining);
        egui::Area::new(egui::Id::new("status-notice"))
            .order(egui::Order::Tooltip)
            .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -12.0))
            .interactable(false)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(SIDEBAR)
                    .stroke(egui::Stroke::new(1.0_f32, DIVIDER))
                    .corner_radius(CORNER_RADIUS)
                    .inner_margin(egui::Margin::symmetric(14, 8))
                    .show(ui, |ui| {
                        ui.set_max_width((ctx.screen_rect().width() - 56.0).clamp(1.0, 520.0));
                        ui.add(egui::Label::new(RichText::new(&self.notice).color(TEXT)).wrap());
                    });
            });
    }

    fn channel_library(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let mut rename = None;
        let mut remove_folder = None;
        let mut folder_drop = None;
        let tab_height = 34.0;
        let (row, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), tab_height),
            egui::Sense::hover(),
        );
        ui.painter().hline(
            row.x_range(),
            row.bottom(),
            egui::Stroke::new(1.0_f32, DIVIDER),
        );
        let mut tab_row = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("folder-tab-row")
                .max_rect(egui::Rect::from_min_max(
                    row.min,
                    row.max - egui::vec2(2.0, 0.0),
                ))
                .layout(egui::Layout::right_to_left(egui::Align::Center)),
        );
        tab_row.set_clip_rect(ui.clip_rect().intersect(row));
        if tab_row
            .add(egui::Button::new(RichText::new("+ 채널").strong().color(TEXT)).fill(SELECTED))
            .clicked()
        {
            self.add_channel = Some(AddChannel {
                folder: self.folder_tab.clone(),
                focus: true,
                ..Default::default()
            });
        }
        if self.folder_tab.is_none() && library_save_button(&mut tab_row).clicked() {
            self.library_dialog_open = true;
        }
        if self.folder_tab.is_none() && folder_sort_button(&mut tab_row).clicked() {
            self.sort_channels_by_folder();
        }
        tab_row.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
            egui::ScrollArea::horizontal()
                .max_height(tab_height)
                .id_salt("folder-tabs")
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        if folder_tab_button(ui, "전체", self.folder_tab.is_none(), false, false)
                            .clicked()
                        {
                            self.folder_tab = None;
                        }
                        for folder in &self.folders {
                            let live = self.channels.iter().any(|channel| {
                                channel.folder.as_ref() == Some(folder)
                                    && channel.videos.iter().any(|video| video.live)
                            });
                            let tab = folder_tab_button(
                                ui,
                                folder,
                                self.folder_tab.as_ref() == Some(folder),
                                live,
                                true,
                            );
                            if tab.drag_started() {
                                tab.dnd_set_drag_payload(FolderDrag(folder.clone()));
                            }
                            if tab.dragged() {
                                ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
                            }
                            if let Some(payload) = tab.dnd_hover_payload::<FolderDrag>()
                                && payload.0 != *folder
                                && let Some(before) =
                                    draw_insert_marker(ui, tab.rect, egui::Direction::LeftToRight)
                                && let Some(moved) = tab.dnd_release_payload::<FolderDrag>()
                            {
                                folder_drop = Some((moved.0.clone(), folder.clone(), before));
                            }
                            if tab.clicked() {
                                self.folder_tab = Some(folder.clone());
                            }
                            tab.context_menu(|ui| {
                                if ui.button("폴더 이름 변경").clicked() {
                                    rename = Some(folder.clone());
                                    ui.close();
                                }
                                if ui
                                    .button("폴더 삭제")
                                    .on_hover_text("채널은 폴더 밖으로 이동합니다")
                                    .clicked()
                                {
                                    remove_folder = Some(folder.clone());
                                    ui.close();
                                }
                            });
                        }
                        self.folder_add_tab(ui);
                    });
                });
        });
        ui.add_space(4.0);
        if let Some((source, target, before)) = folder_drop {
            self.reorder_folder(&source, &target, before);
        }
        if let Some(folder) = rename {
            self.edit_folder(Some(folder));
        }
        if let Some(folder) = remove_folder {
            let mut folders = self.folders.clone();
            folders.retain(|name| *name != folder);
            let mut channels = self.channels.clone();
            for channel in &mut channels {
                if channel.folder.as_ref() == Some(&folder) {
                    channel.folder = None;
                }
            }
            self.save_library(channels, folders);
        }
        let members: Vec<_> = self
            .channels
            .iter()
            .enumerate()
            .filter(|(_, channel)| {
                self.folder_tab
                    .as_ref()
                    .is_none_or(|folder| channel.folder.as_ref() == Some(folder))
            })
            .collect();
        if members.is_empty() {
            let empty = if self.folder_tab.is_some() {
                "이 폴더에 등록된 채널이 없습니다"
            } else {
                "등록된 채널이 없습니다"
            };
            ui.label(RichText::new(empty).size(12.0).color(MUTED));
            return;
        }
        let mut clicked = None;
        let mut edit = None;
        let mut channel_drop = None;
        egui::ScrollArea::vertical()
            .id_salt(("folder-channels", &self.folder_tab))
            .max_height(ui.available_height())
            .show(ui, |ui| {
                let width = ui.available_width();
                let gap = ui.spacing().item_spacing.x;
                let columns = (((width + gap) / (244.0 + gap)).floor() as usize).max(3);
                let card_width = (width - gap * (columns - 1) as f32) / columns as f32;
                for row in members.chunks(columns) {
                    ui.horizontal(|ui| {
                        for &(index, channel) in row {
                            let (select, settings, dropped) = channel_row(
                                ui,
                                channel,
                                index == self.selected,
                                &mut self.thumbnails,
                                card_width,
                            );
                            if let Some(dropped) = dropped {
                                channel_drop = Some((index, dropped));
                            }
                            if select {
                                clicked = Some(index);
                            }
                            if settings {
                                edit = Some(ChannelEditor {
                                    url: channel.url.clone(),
                                    title: channel.custom_title.clone().unwrap_or_default(),
                                    folder: channel.folder.clone(),
                                    confirming_delete: false,
                                    error: String::new(),
                                });
                            }
                        }
                    });
                }
            });
        if let Some((target, dropped)) = channel_drop {
            self.reorder_channel(&dropped.source, target, dropped.before);
        }
        if let Some(edit) = edit {
            self.channel_editor = Some(edit);
        }
        if let Some(index) = clicked
            && (index != self.selected || self.pending_url.is_none())
        {
            self.select(index);
            self.fetch(ctx, self.channels[index].url.clone(), FetchAction::Refresh);
        }
    }

    fn reorder_channel(&mut self, source: &str, target: usize, before: bool) {
        let Some(source_index) = self
            .channels
            .iter()
            .position(|channel| channel.url == source)
        else {
            return;
        };
        let destination = drop_index(source_index, target, before);
        if source_index == destination {
            return;
        }
        let mut channels = self.channels.clone();
        let moved = channels.remove(source_index);
        channels.insert(destination, moved);
        self.save_channel_order(channels);
    }

    fn sort_channels_by_folder(&mut self) {
        let mut channels = self.channels.clone();
        channels.sort_by_cached_key(|channel| {
            channel
                .folder
                .as_ref()
                .and_then(|folder| self.folders.iter().position(|name| name == folder))
                .unwrap_or(self.folders.len())
        });
        if !channels
            .iter()
            .zip(&self.channels)
            .all(|(a, b)| a.url == b.url)
        {
            self.save_channel_order(channels);
        }
    }

    fn save_channel_order(&mut self, channels: Vec<Channel>) {
        let selected_url = self
            .channels
            .get(self.selected)
            .map(|channel| channel.url.clone());
        if self.save_library(channels, self.folders.clone())
            && let Some(url) = selected_url
            && let Some(index) = self.channels.iter().position(|channel| channel.url == url)
        {
            self.selected = index;
        }
    }

    fn reorder_folder(&mut self, source: &str, target: &str, before: bool) {
        let (Some(source), Some(target)) = (
            self.folders.iter().position(|folder| folder == source),
            self.folders.iter().position(|folder| folder == target),
        ) else {
            return;
        };
        let destination = drop_index(source, target, before);
        if source != destination {
            let mut folders = self.folders.clone();
            let moved = folders.remove(source);
            folders.insert(destination, moved);
            self.save_library(self.channels.clone(), folders);
        }
    }

    fn channel_add_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut draft) = self.add_channel.take() else {
            return;
        };
        let mut close = false;
        let mut submit = false;
        let modal = channel_dialog("add-channel-dialog").show(ctx, |ui| {
            let width = 390.0;
            ui.set_width(width);
            ui.horizontal(|ui| {
                let (icon, _) =
                    ui.allocate_exact_size(egui::Vec2::splat(40.0), egui::Sense::hover());
                ui.painter().rect_filled(icon, CORNER_RADIUS, SURFACE);
                ui.painter().text(
                    icon.center(),
                    egui::Align2::CENTER_CENTER,
                    "+",
                    egui::FontId::proportional(25.0),
                    ACCENT,
                );
                ui.label(RichText::new("채널 추가").size(20.0).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    close = ui.button("×").on_hover_text("닫기").clicked();
                });
            });
            ui.add_space(12.0);
            ui.label(
                RichText::new("YouTube 채널 주소")
                    .size(12.0)
                    .strong()
                    .color(MUTED),
            );
            let field = ui.add(
                egui::TextEdit::singleline(&mut draft.input)
                    .hint_text("채널 주소 또는 @핸들")
                    .desired_width(width)
                    .margin(egui::Vec2::new(10.0, 9.0)),
            );
            if draft.focus {
                field.request_focus();
                draft.focus = false;
            }
            ui.add_space(4.0);
            ui.label(RichText::new("폴더 위치").size(12.0).strong().color(MUTED));
            channel_folder_picker(ui, width, &self.folders, &mut draft.folder, false);
            if !draft.error.is_empty() {
                ui.label(RichText::new(&draft.error).color(LIVE_TEXT));
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    submit = ui
                        .add(
                            egui::Button::new(RichText::new("추가").strong().color(BACKGROUND))
                                .fill(ACCENT)
                                .min_size(egui::vec2(69.0, 30.0)),
                        )
                        .clicked()
                        || (field.lost_focus() && ui.input(|input| input.key_pressed(Key::Enter)));
                    close |= ui.button("취소").clicked();
                });
            });
        });
        if submit {
            match youtube::channel_url(&draft.input) {
                Ok(url) => {
                    if let Some(index) = self.channels.iter().position(|channel| channel.url == url)
                    {
                        self.select(index);
                        self.fetch(ctx, url, FetchAction::Refresh);
                    } else {
                        self.fetch(ctx, url, FetchAction::Add(draft.folder.clone()));
                    }
                    return;
                }
                Err(error) => draft.error = error,
            }
        }
        if !close && !modal.should_close() {
            self.add_channel = Some(draft);
        }
    }

    fn channel_edit_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut editor) = self.channel_editor.take() else {
            return;
        };
        let Some(index) = self
            .channels
            .iter()
            .position(|channel| channel.url == editor.url)
        else {
            return;
        };
        let channel = &self.channels[index];
        let original = channel.source_title().to_owned();
        let avatar = channel
            .avatar
            .as_deref()
            .and_then(|url| self.thumbnails.avatar(ctx, url));
        let mut close = false;
        let mut apply = false;
        let mut delete = false;
        let modal = channel_dialog("channel-editor-dialog").show(ctx, |ui| {
            let width = 390.0;
            ui.set_width(width);
            ui.horizontal(|ui| {
                let (rect, _) =
                    ui.allocate_exact_size(egui::Vec2::splat(44.0), egui::Sense::hover());
                paint_channel_avatar(ui, rect, &original, avatar);
                ui.vertical(|ui| {
                    ui.label(RichText::new("채널 설정").size(20.0).strong());
                    ui.add_sized(
                        [258.0, 18.0],
                        egui::Label::new(RichText::new(&original).size(13.0).color(MUTED))
                            .truncate(),
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    close = ui.button("×").on_hover_text("닫기").clicked();
                });
            });
            ui.add_space(12.0);
            ui.label(RichText::new("표시 이름").size(12.0).strong().color(MUTED));
            let name = ui.add(
                egui::TextEdit::singleline(&mut editor.title)
                    .hint_text(&original)
                    .desired_width(width)
                    .char_limit(100)
                    .margin(egui::Vec2::new(10.0, 9.0)),
            );
            ui.add_space(4.0);
            ui.label(RichText::new("폴더 위치").size(12.0).strong().color(MUTED));
            channel_folder_picker(ui, width, &self.folders, &mut editor.folder, true);
            ui.add_space(4.0);
            ui.label(
                RichText::new("YouTube 채널 주소")
                    .size(12.0)
                    .strong()
                    .color(MUTED),
            );
            ui.add(
                egui::TextEdit::singleline(&mut editor.url.as_str())
                    .desired_width(width)
                    .margin(egui::Vec2::new(10.0, 9.0)),
            );
            if !editor.error.is_empty() {
                ui.label(RichText::new(&editor.error).color(LIVE_TEXT));
            }
            ui.add_space(10.0);
            if editor.confirming_delete {
                egui::Frame::new()
                    .fill(LIVE_BG)
                    .corner_radius(CORNER_RADIUS)
                    .inner_margin(egui::Margin::symmetric(11, 8))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.label(RichText::new("이 채널을 목록에서 삭제할까요?").color(TEXT));
                    });
            }
            ui.horizontal(|ui| {
                if !editor.confirming_delete
                    && ui
                        .button(RichText::new("채널 삭제").color(LIVE_TEXT))
                        .clicked()
                {
                    editor.confirming_delete = true;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if editor.confirming_delete {
                        delete = ui
                            .add(
                                egui::Button::new(RichText::new("삭제 확인").strong().color(TEXT))
                                    .fill(Color32::from_rgb(160, 40, 58)),
                            )
                            .clicked();
                        if ui.button("취소").clicked() {
                            editor.confirming_delete = false;
                        }
                    } else {
                        apply = ui
                            .add(
                                egui::Button::new(RichText::new("저장").strong().color(BACKGROUND))
                                    .fill(ACCENT)
                                    .min_size(egui::vec2(69.0, 30.0)),
                            )
                            .clicked()
                            || (name.lost_focus()
                                && ui.input(|input| input.key_pressed(Key::Enter)));
                        close |= ui.button("취소").clicked();
                    }
                });
            });
        });
        if apply {
            let mut channels = self.channels.clone();
            let title = editor.title.trim();
            channels[index].custom_title =
                (!title.is_empty() && title != original).then(|| title.to_owned());
            channels[index].folder = editor.folder.clone();
            if self.save_library(channels, self.folders.clone()) {
                return;
            }
            editor.error = self.notice.clone();
        } else if delete {
            if self.delete_channel(ctx, index) {
                return;
            }
            editor.error = self.notice.clone();
        }
        if !close && !modal.should_close() {
            self.channel_editor = Some(editor);
        }
    }

    fn delete_channel(&mut self, ctx: &egui::Context, index: usize) -> bool {
        let mut channels = self.channels.clone();
        let removed = channels.remove(index);
        if !self.save_library(channels, self.folders.clone()) {
            return false;
        }
        self.archives.remove(&removed.url);
        if self
            .archive_fetch
            .as_ref()
            .is_some_and(|fetch| fetch.url == removed.url)
        {
            self.archive_fetch = None;
        }
        if self.pending_url.as_deref() == Some(removed.url.as_str()) {
            self.token += 1;
            self.pending_url = None;
        }
        if self.playing_channel.as_deref() == Some(removed.url.as_str()) {
            self.stop();
        }
        if index < self.selected {
            self.selected -= 1;
        } else if index == self.selected {
            self.page = 0;
            self.selected = self.selected.min(self.channels.len().saturating_sub(1));
            if self.pending_url.is_none()
                && let Some(channel) = self.channels.get(self.selected)
            {
                self.fetch(ctx, channel.url.clone(), FetchAction::Refresh);
            }
        }
        true
    }

    fn save_library(&mut self, channels: Vec<Channel>, folders: Vec<String>) -> bool {
        match save(&self.config, &channels, &folders) {
            Ok(()) => {
                self.channels = channels;
                self.folders = folders;
                if self
                    .folder_tab
                    .as_ref()
                    .is_some_and(|tab| !self.folders.contains(tab))
                {
                    self.folder_tab = None;
                }
                true
            }
            Err(error) => {
                self.show_notice(format!("채널과 폴더를 저장하지 못했습니다. {error}"));
                false
            }
        }
    }

    fn edit_folder(&mut self, original: Option<String>) {
        self.folder_editor = Some(FolderEditor {
            name: original.clone().unwrap_or_default(),
            original,
            error: String::new(),
            focus: true,
        });
    }

    fn folder_add_tab(&mut self, ui: &mut egui::Ui) {
        if !self
            .folder_editor
            .as_ref()
            .is_some_and(|editor| editor.original.is_none())
        {
            if folder_tab_button(ui, "+", false, false, false)
                .on_hover_text("폴더 추가")
                .clicked()
            {
                self.edit_folder(None);
                ui.ctx().request_repaint();
            }
            return;
        }

        let Some(mut editor) = self.folder_editor.take() else {
            return;
        };
        let field = ui.add(
            egui::TextEdit::singleline(&mut editor.name)
                .hint_text("폴더 이름")
                .desired_width(100.0)
                .char_limit(40),
        );
        if editor.focus {
            field.request_focus();
            field.scroll_to_me(Some(egui::Align::Max));
            editor.focus = false;
        }
        let enter = field.lost_focus() && ui.input(|input| input.key_pressed(Key::Enter));
        let save = ui.small_button("✓").on_hover_text("폴더 만들기").clicked();
        let cancel = ui.small_button("×").on_hover_text("취소").clicked();
        if cancel {
            return;
        }
        if (enter || save) && self.save_folder_editor(&mut editor) {
            return;
        }
        if !editor.error.is_empty() {
            field.on_hover_text(&editor.error);
        }
        self.folder_editor = Some(editor);
    }

    fn folder_dialog(&mut self, ctx: &egui::Context) {
        if self
            .folder_editor
            .as_ref()
            .is_some_and(|editor| editor.original.is_none())
        {
            return;
        }
        let Some(mut editor) = self.folder_editor.take() else {
            return;
        };
        let mut open = true;
        let mut submit = false;
        egui::Window::new("폴더 이름 변경")
            .id(egui::Id::new("channel-folder-editor"))
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                let field = ui.add(
                    egui::TextEdit::singleline(&mut editor.name)
                        .hint_text("폴더 이름")
                        .char_limit(40),
                );
                if editor.focus {
                    field.request_focus();
                    editor.focus = false;
                }
                if ctx.input(|input| input.key_pressed(Key::Enter)) && field.lost_focus() {
                    submit = true;
                }
                if !editor.error.is_empty() {
                    ui.label(RichText::new(&editor.error).color(LIVE_TEXT));
                }
                submit |= ui.button("저장").clicked();
            });
        if open && (!submit || !self.save_folder_editor(&mut editor)) {
            self.folder_editor = Some(editor);
        }
    }

    fn save_folder_editor(&mut self, editor: &mut FolderEditor) -> bool {
        let name = editor.name.trim();
        if name.is_empty() {
            editor.error = "폴더 이름을 입력하세요.".into();
        } else if editor.original.as_deref() == Some(name) {
            return true;
        } else if self.folders.iter().any(|folder| folder == name) {
            editor.error = "같은 이름의 폴더가 있습니다.".into();
        } else {
            let mut folders = self.folders.clone();
            let mut channels = self.channels.clone();
            if let Some(original) = editor.original.as_ref() {
                if let Some(folder) = folders.iter_mut().find(|folder| *folder == original) {
                    *folder = name.to_owned();
                }
                for channel in &mut channels {
                    if channel.folder.as_ref() == Some(original) {
                        channel.folder = Some(name.to_owned());
                    }
                }
            } else {
                folders.push(name.to_owned());
            }
            let show_folder = editor.original.is_none() || self.folder_tab == editor.original;
            if self.save_library(channels, folders) {
                if show_folder {
                    self.folder_tab = Some(name.to_owned());
                }
                return true;
            }
            return false;
        }
        self.show_notice(editor.error.clone());
        editor.focus = true;
        false
    }

    fn set_video_view(&mut self, ctx: &egui::Context, view: VideoView) {
        let was_fullscreen = self.video_view == VideoView::Fullscreen;
        let fullscreen = view == VideoView::Fullscreen;
        self.video_view = view;
        if fullscreen != was_fullscreen {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(fullscreen));
        }
        if fullscreen {
            match display_inhibit::DisplayInhibit::new() {
                Ok(inhibit) => self.display_inhibit = Some(inhibit),
                Err(error) => eprintln!("Could not inhibit display idle: {error}"),
            }
        } else {
            self.display_inhibit = None;
        }
        self.fullscreen_pointer_activity = Instant::now();
        self.pending_video_click = None;
        self.controls_activity = Instant::now();
        ctx.request_repaint();
    }

    fn video_panel(&mut self, ui: &mut egui::Ui) {
        let title_space = if self.video.is_some() && self.video_view == VideoView::Normal {
            24.0
        } else {
            0.0
        };
        let size = egui::vec2(
            ui.available_width(),
            (ui.available_height() - title_space).max(1.0),
        );
        let texture_limit = ui.input(|input| input.max_texture_side).max(1);
        let density = ui.ctx().pixels_per_point();
        self.video_render_target =
            [size.x, size.y].map(|edge| ((edge * density).ceil() as usize).clamp(1, texture_limit));
        let (area, response) = ui.allocate_exact_size(size, egui::Sense::click());
        ui.painter().rect_filled(
            area,
            if self.video_view != VideoView::Normal {
                0
            } else {
                CORNER_RADIUS
            },
            VIDEO_BG,
        );
        let mut picture = area;
        if let Some(frame) = &self.frame {
            picture = fit_rect(frame.size(), area);
            ui.painter().image(frame.id(), picture, UV, Color32::WHITE);
        } else {
            let center = area.center();
            let text = if self.video.is_some() {
                if self.player.as_ref().is_some_and(|player| player.finished) {
                    "다시 재생하려면 영상을 선택하세요"
                } else {
                    "동영상을 불러오는 중"
                }
            } else if self.channels.is_empty() {
                "채널 주소를 입력해 시작하세요"
            } else if self.video_list_open {
                "오른쪽 목록에서 재생할 동영상을 선택하세요"
            } else {
                "영상 목록을 열어 재생할 동영상을 선택하세요"
            };
            ui.painter()
                .circle_filled(center - egui::vec2(0.0, 17.0), 24.0, SURFACE);
            triangle(ui, center - egui::vec2(0.0, 17.0), 8.0, ACCENT);
            ui.painter().text(
                center + egui::vec2(0.0, 31.0),
                egui::Align2::CENTER_CENTER,
                text,
                egui::FontId::proportional(15.0),
                MUTED,
            );
        }

        if let Some(video) = &self.video {
            response.context_menu(|ui| {
                if ui.button("영상 주소를 브라우저로 열기").clicked() {
                    ui.ctx()
                        .open_url(egui::OpenUrl::new_tab(player::video_url(&video.id)));
                    ui.close();
                }
            });
            if video.live {
                live_badge(ui.painter(), area.min + egui::vec2(12.0, 12.0));
            }
            let video_title = video.title.clone();
            let controls_area = if picture.width() >= 360.0 {
                picture
            } else {
                area
            };
            let overlay = egui::Rect::from_min_max(
                egui::pos2(
                    controls_area.left(),
                    (controls_area.bottom() - 82.0).max(area.top()),
                ),
                controls_area.right_bottom(),
            );
            let (moved, over_overlay) = ui.input(|input| {
                let pointer = input.pointer.hover_pos();
                (
                    pointer.is_some_and(|pos| area.contains(pos))
                        && input.pointer.delta() != egui::Vec2::ZERO,
                    pointer.is_some_and(|pos| overlay.contains(pos)),
                )
            });
            if moved {
                self.controls_activity = Instant::now();
            }
            let remaining = CONTROLS_TIMEOUT.saturating_sub(self.controls_activity.elapsed());
            let show_controls = over_overlay
                || self.seek_preview.is_some()
                || self.frame.is_none()
                || !remaining.is_zero()
                || self
                    .player
                    .as_ref()
                    .is_some_and(|player| player.paused || player.finished);
            if !remaining.is_zero() {
                ui.ctx().request_repaint_after(remaining);
            }
            let now = ui.input(|input| input.time);
            let click = response
                .interact_pointer_pos()
                .filter(|pos| response.clicked() && !(show_controls && overlay.contains(*pos)));
            let double_click = self
                .pending_video_click
                .is_some_and(|(deadline, previous)| {
                    now <= deadline && click.is_some_and(|pos| pos.distance(previous) <= 12.0)
                });
            if double_click {
                self.set_video_view(ui.ctx(), self.video_view.next());
            } else {
                if self
                    .pending_video_click
                    .is_some_and(|(deadline, _)| now >= deadline || click.is_some())
                {
                    self.pending_video_click = None;
                    self.toggle_playback();
                }
                if let Some(pos) = click {
                    let delay = ui
                        .ctx()
                        .options(|options| options.input_options.max_double_click_delay);
                    self.pending_video_click = Some((now + delay, pos));
                }
                if let Some((deadline, _)) = self.pending_video_click {
                    ui.ctx()
                        .request_repaint_after(Duration::from_secs_f64((deadline - now).max(0.0)));
                }
            }
            if show_controls {
                self.playback_controls(ui, overlay);
            }
            if self.video_view == VideoView::Normal {
                ui.add(egui::Label::new(RichText::new(video_title).size(14.0).strong()).truncate());
            }
        } else if self.video_view != VideoView::Normal {
            let rect = egui::Rect::from_min_size(
                area.right_bottom() - egui::vec2(47.0, 43.0),
                egui::vec2(35.0, 30.0),
            );
            let mut controls = ui.new_child(egui::UiBuilder::new().max_rect(rect));
            if fullscreen_button(&mut controls, VideoView::Fullscreen).clicked() {
                self.set_video_view(ui.ctx(), VideoView::Normal);
            }
        }
    }

    fn toggle_playback(&mut self) {
        self.controls_activity = Instant::now();
        let Some(player) = &mut self.player else {
            return;
        };
        if player.finished {
            if let Some(video) = self.video.clone() {
                self.play(&video);
            }
        } else {
            player.toggle_pause();
        }
    }

    fn playback_controls(&mut self, ui: &mut egui::Ui, overlay: egui::Rect) {
        let (Some(player), Some(video)) = (&mut self.player, &self.video) else {
            return;
        };
        let mut gradient = egui::Mesh::default();
        gradient.colored_vertex(overlay.left_top(), Color32::TRANSPARENT);
        gradient.colored_vertex(overlay.right_top(), Color32::TRANSPARENT);
        gradient.colored_vertex(overlay.right_bottom(), Color32::from_black_alpha(232));
        gradient.colored_vertex(overlay.left_bottom(), Color32::from_black_alpha(232));
        gradient.add_triangle(0, 1, 2);
        gradient.add_triangle(0, 2, 3);
        ui.painter().add(gradient);

        let rect = overlay.shrink2(egui::vec2(12.0, 8.0));
        let mut controls = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("playback-overlay")
                .max_rect(rect)
                .layout(egui::Layout::bottom_up(egui::Align::LEFT)),
        );
        controls.set_clip_rect(ui.clip_rect().intersect(overlay));
        controls.spacing_mut().item_spacing.y = 3.0;
        let duration = player
            .number(c"duration")
            .or_else(|| {
                video
                    .duration
                    .filter(|_| !video.live)
                    .map(|seconds| seconds as f64)
            })
            .filter(|duration| *duration > 0.0);
        let position = player.number(c"time-pos").unwrap_or(0.0);
        let mut shown_position = self.seek_preview.unwrap_or(position).max(0.0);
        let mut toggle_pause = false;
        let mut toggle_fullscreen = false;
        let mut quality = player.quality;
        let mut volume = player.number(c"volume").unwrap_or(100.0).round() as u8;
        let mut volume_changed = false;
        controls.horizontal(|ui| {
            toggle_pause = playback_button(ui, player.paused, player.finished).clicked();
            let slider = ui
                .scope(|ui| {
                    ui.spacing_mut().slider_width = (ui.available_width() * 0.2).clamp(42.0, 76.0);
                    ui.visuals_mut().selection.bg_fill = ACCENT;
                    ui.add(
                        egui::Slider::new(&mut volume, 0..=100)
                            .show_value(false)
                            .trailing_fill(true),
                    )
                })
                .inner
                .on_hover_text(format!("볼륨 {volume}%"));
            volume_changed = slider.changed();
            if volume_changed || slider.dragged() {
                self.controls_activity = Instant::now();
            }
            if let Some(duration) = duration {
                shown_position = shown_position.min(duration);
                ui.label(
                    RichText::new(format!(
                        "{} / {}",
                        clock(shown_position as u64),
                        clock(duration as u64)
                    ))
                    .size(12.0)
                    .color(TEXT),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                toggle_fullscreen = fullscreen_button(ui, self.video_view).clicked();
                let tooltip = player.number(c"height").map_or_else(
                    || "화질 선택".into(),
                    |height| format!("화질 선택 · 현재 재생 {height:.0}p"),
                );
                let quality_button = ui
                    .add(
                        egui::Button::new(quality_label(quality))
                            .min_size(egui::vec2(66.0, ui.spacing().interact_size.y)),
                    )
                    .on_hover_text(tooltip);
                let screen = ui.ctx().screen_rect();
                let space_above = quality_button.rect.top() - screen.top();
                let space_below = screen.bottom() - quality_button.rect.bottom();
                let menu_width = 72.0_f32.min(screen.width());
                let menu = egui::Popup::menu(&quality_button)
                    .align(egui::RectAlign::TOP_END)
                    .width(menu_width)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show(|ui| {
                        let margin = egui::Frame::popup(ui.style()).inner_margin;
                        let max_height = (space_above.max(space_below) - margin.sum().y)
                            .max(ui.spacing().interact_size.y);
                        ui.set_min_width((menu_width - margin.sum().x).max(0.0));
                        egui::ScrollArea::vertical()
                            .max_height(max_height)
                            .show(ui, |ui| {
                                for option in std::iter::once(None)
                                    .chain(player.available_qualities.iter().copied().map(Some))
                                {
                                    if ui
                                        .selectable_value(
                                            &mut quality,
                                            option,
                                            quality_label(option),
                                        )
                                        .clicked()
                                    {
                                        ui.close();
                                    }
                                }
                            });
                    });
                if menu.is_some() {
                    self.controls_activity = Instant::now();
                }
            });
        });
        if volume_changed && let Err(error) = player.set_volume(volume) {
            self.notice = format!("볼륨을 변경하지 못했습니다. {error}");
            self.notice_at = Instant::now();
        }
        if let Some(duration) = duration {
            controls.spacing_mut().slider_width = rect.width();
            controls.visuals_mut().selection.bg_fill = ACCENT;
            controls.visuals_mut().widgets.inactive.bg_fill = Color32::from_white_alpha(75);
            let slider = controls
                .add(
                    egui::Slider::new(&mut shown_position, 0.0..=duration)
                        .show_value(false)
                        .trailing_fill(true),
                )
                .on_hover_text("재생 위치");
            if slider.dragged() {
                self.seek_preview = Some(shown_position);
            }
            if slider.drag_stopped() || (slider.changed() && !slider.dragged()) {
                player.seek(shown_position);
                self.seek_preview = None;
                self.controls_activity = Instant::now();
            }
        }
        if quality != player.quality {
            let start = if video.live {
                None
            } else {
                player.position_for(&video.id)
            };
            match player.change_quality(&video.id, start, quality) {
                Ok(()) => {
                    self.seek_preview = None;
                    self.controls_activity = Instant::now();
                }
                Err(error) => self.show_notice(format!("화질을 변경하지 못했습니다. {error}")),
            }
        }
        if toggle_pause {
            self.toggle_playback();
        }
        if toggle_fullscreen {
            self.set_video_view(ui.ctx(), self.video_view.next());
        }
    }

    fn video_list(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let list_bottom_margin = 5.0 / ctx.pixels_per_point();
        let footer_height = 30.0 + list_bottom_margin;
        let spacing = ui.spacing().item_spacing.y;
        let body_height = ui.available_height() - footer_height - ui.spacing().interact_size.y;
        let page_size = ((body_height / (LIST_ROW_HEIGHT + spacing)).floor() as usize)
            .clamp(1, VIDEOS_PER_PAGE);
        egui::TopBottomPanel::bottom("video-list-navigation")
            .exact_height(footer_height)
            .show_separator_line(false)
            .frame(egui::Frame::new())
            .show_inside(ui, |ui| {
                self.video_list_navigation(ctx, ui, list_bottom_margin, page_size);
            });
        if self.show_playlist {
            self.playlist_panel(ctx, ui, page_size);
        } else {
            self.shelf(ctx, ui, page_size);
        }
    }

    fn video_list_navigation(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        list_bottom_margin: f32,
        page_size: usize,
    ) {
        ui.visuals_mut().widgets.hovered.bg_stroke = egui::Stroke::NONE;
        ui.spacing_mut().button_padding.x = 4.0;
        let rect = ui.available_rect_before_wrap();
        let icons_left = rect.left();
        let center_y = rect.center().y + list_bottom_margin * 0.5 - 2.0 / ctx.pixels_per_point();
        let control = |left, width| {
            egui::Rect::from_min_size(egui::pos2(left, center_y - 11.0), egui::vec2(width, 22.0))
        };
        let playlist = ui.put(
            control(icons_left + 52.0, 23.0),
            egui::Button::new("").selected(self.show_playlist),
        );
        let center = playlist.rect.center();
        let color = ui.style().interact(&playlist).fg_stroke.color;
        for y in [-4.0, 0.0, 4.0] {
            ui.painter().line_segment(
                [center + egui::vec2(-7.0, y), center + egui::vec2(0.0, y)],
                egui::Stroke::new(1.5_f32, color),
            );
        }
        triangle(ui, center + egui::vec2(5.0, 0.0), 3.0, color);
        playlist.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "플레이리스트")
        });
        let playlist = playlist.on_hover_text("플레이리스트");
        if playlist.clicked() && !self.show_playlist {
            self.page = 0;
            self.show_playlist = true;
        }
        playlist.context_menu(|ui| {
            let playing = self.playlist_playback.is_some();
            let label = if playing {
                "전체 재생 중지"
            } else {
                "전체 재생"
            };
            if ui
                .add_enabled(
                    playing || !self.playlist.is_empty(),
                    egui::Button::new(label),
                )
                .clicked()
            {
                if playing {
                    self.stop();
                } else {
                    self.play_playlist_from(0);
                }
                ui.close();
            }
        });

        for (index, (archive, icon, title)) in
            [(false, "≡", "영상 목록"), (true, "", "라이브 목록")]
                .into_iter()
                .enumerate()
        {
            let response = ui.put(
                control(icons_left + index as f32 * 26.0, 23.0),
                egui::Button::new(RichText::new(icon).size(16.0))
                    .selected(!self.show_playlist && self.show_archive == archive),
            );
            if archive {
                let center = response.rect.center();
                let color = ui.style().interact(&response).fg_stroke.color;
                ui.painter().circle_filled(center, 1.8, color);
                for side in [-1.0, 1.0] {
                    for radius in [4.5, 7.5] {
                        let points = (-4..=4)
                            .map(|step| {
                                let angle = step as f32 * 0.17;
                                center + radius * egui::vec2(side * angle.cos(), angle.sin())
                            })
                            .collect::<Vec<_>>();
                        ui.painter().add(egui::Shape::line(
                            points,
                            egui::Stroke::new(1.35_f32, color),
                        ));
                    }
                }
            }
            response
                .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, title));
            let response = response.on_hover_text(title);
            if response.clicked() {
                if self.show_playlist || self.show_archive != archive {
                    self.page = 0;
                }
                self.show_archive = archive;
                self.show_playlist = false;
            }
            response.context_menu(|ui| {
                let ready = if archive {
                    self.archive_fetch.is_none()
                } else {
                    self.pending_url.is_none()
                };
                if let Some(channel) = self.channels.get(self.selected)
                    && ui
                        .add_enabled(ready, egui::Button::new("새로 고침"))
                        .clicked()
                {
                    let url = channel.url.clone();
                    if archive {
                        self.fetch_archive(ctx, url);
                    } else {
                        self.fetch(ctx, url, FetchAction::Refresh);
                    }
                    ui.close();
                }
            });
        }

        let count = if self.show_playlist {
            self.playlist.len()
        } else {
            self.channels.get(self.selected).map_or(0, |channel| {
                if self.show_archive {
                    self.archives
                        .get(&channel.url)
                        .and_then(|result| result.as_ref().ok())
                        .map_or(0, Vec::len)
                } else {
                    channel.videos.len().min(VIDEO_LIST_LIMIT)
                }
            })
        };
        let pages = count.div_ceil(page_size).max(1);
        self.page = self.page.min(pages - 1);
        {
            let center = rect.right() - 46.0;
            if ui
                .put(
                    control(center - 46.0, 22.0),
                    egui::Button::new("‹").sense(if self.page > 0 {
                        egui::Sense::click()
                    } else {
                        egui::Sense::hover()
                    }),
                )
                .on_hover_text("이전 페이지")
                .clicked()
            {
                self.page -= 1;
            }
            ui.painter().text(
                egui::pos2(center, center_y),
                egui::Align2::CENTER_CENTER,
                format!("{}/{}", self.page + 1, pages),
                egui::FontId::proportional(12.0),
                MUTED,
            );
            if ui
                .put(
                    control(center + 24.0, 22.0),
                    egui::Button::new("›").sense(if self.page + 1 < pages {
                        egui::Sense::click()
                    } else {
                        egui::Sense::hover()
                    }),
                )
                .on_hover_text("다음 페이지")
                .clicked()
            {
                self.page += 1;
            }
        }
    }

    fn shelf(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, page_size: usize) {
        let Some(channel) = self.channels.get(self.selected) else {
            ui.label(
                RichText::new("하단에서 채널을 선택하세요")
                    .size(12.0)
                    .color(MUTED),
            );
            return;
        };
        let live_count = channel.videos.iter().filter(|video| video.live).count();
        let can_refresh = if self.show_archive {
            self.archive_fetch.is_none()
        } else {
            self.pending_url.is_none()
        };
        let mut refresh = false;
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                refresh = list_header_button(ui, "↻", "새로 고침", can_refresh).clicked();
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let title = egui::Label::new(
                        RichText::new(channel.display_title()).size(13.0).strong(),
                    )
                    .truncate();
                    if live_count == 0 {
                        ui.add(title);
                    } else {
                        let label = format!("● 라이브 중 {live_count}");
                        let width = ui
                            .painter()
                            .layout_no_wrap(
                                label.clone(),
                                egui::FontId::proportional(11.0),
                                LIVE_INDICATOR,
                            )
                            .size()
                            .x;
                        let title_width =
                            (ui.available_width() - width - ui.spacing().item_spacing.x).max(0.0);
                        ui.scope(|ui| {
                            ui.set_max_width(title_width);
                            ui.add(title);
                        });
                        ui.label(RichText::new(label).size(11.0).color(LIVE_INDICATOR));
                    }
                });
            });
        });
        if refresh {
            let url = channel.url.clone();
            if self.show_archive {
                self.fetch_archive(ctx, url);
            } else {
                self.fetch(ctx, url, FetchAction::Refresh);
            }
        }
        let channel = &self.channels[self.selected];
        let videos: &[Video] = if self.show_archive {
            match self.archives.get(&channel.url) {
                Some(Ok(videos)) => videos,
                Some(Err(error)) => {
                    let message = if self
                        .archive_fetch
                        .as_ref()
                        .is_some_and(|fetch| fetch.url == channel.url)
                    {
                        "라이브 목록을 불러오는 중…"
                    } else {
                        error
                    };
                    ui.label(RichText::new(message).color(MUTED));
                    return;
                }
                None => {
                    if self.archive_fetch.is_none() {
                        self.fetch_archive(ctx, channel.url.clone());
                    }
                    ui.label(RichText::new("라이브 목록을 불러오는 중…").color(MUTED));
                    return;
                }
            }
        } else {
            &channel.videos[..channel.videos.len().min(VIDEO_LIST_LIMIT)]
        };
        if videos.is_empty() {
            if self.show_archive {
                ui.label(RichText::new("표시할 지난 라이브 방송이 없습니다").color(MUTED));
            } else if self.pending_url.is_none() {
                ui.label(RichText::new("표시할 공개 영상이 없습니다").color(MUTED));
            }
        }
        let start = self.page * page_size;
        let end = (start + page_size).min(videos.len());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let (midnight, until_midnight) = youtube::korea_day(now);
        ctx.request_repaint_after(Duration::from_secs(until_midnight));
        let channel_id = channel.url.as_str();
        let mut selected = None;
        let mut queued = None;
        let gap = ui.spacing().item_spacing.y;
        let card_height = ((ui.available_height() - gap * (page_size - 1) as f32)
            / page_size as f32)
            .clamp(12.0, 77.0);
        ui.push_id((channel_id, self.show_archive, self.page), |ui| {
            for video in &videos[start..end] {
                let card = egui::vec2(ui.available_width(), card_height);
                let (rect, response) = ui.allocate_exact_size(card, egui::Sense::click());
                if ui.is_rect_visible(rect) {
                    let texture = self.thumbnails.get(ctx, &video.id);
                    let current = self
                        .video
                        .as_ref()
                        .is_some_and(|active| active.id == video.id);
                    let is_new = video
                        .published_at
                        .is_some_and(|published| (midnight..=now).contains(&published));
                    video_card(
                        ui,
                        rect,
                        video,
                        texture,
                        current,
                        response.hovered(),
                        is_new,
                        self.show_archive,
                    );
                }
                response.context_menu(|ui| {
                    let exists = self.playlist.iter().any(|entry| entry.video.id == video.id);
                    if ui
                        .add_enabled(
                            !exists,
                            egui::Button::new(if exists {
                                "리스트에 추가됨"
                            } else {
                                "리스트 추가"
                            }),
                        )
                        .clicked()
                    {
                        queued = Some(PlaylistEntry {
                            video: video.clone(),
                            channel_url: channel.url.clone(),
                            channel_title: channel.display_title().to_owned(),
                        });
                        ui.close();
                    }
                });
                if response.on_hover_text(&video.title).clicked() {
                    selected = Some(video.clone());
                }
            }
        });
        if let Some(entry) = queued {
            self.add_to_playlist(entry);
        }
        if let Some(video) = selected {
            self.play(&video);
        }
    }
    fn playlist_panel(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, page_size: usize) {
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if list_header_button(ui, "↻", "새로 고침", true).clicked() {
                    let path = self.config.with_file_name("playlist.json");
                    let result = match fs::read(path) {
                        Ok(bytes) => {
                            serde_json::from_slice(&bytes).map_err(|error| error.to_string())
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            Ok(Vec::new())
                        }
                        Err(error) => Err(error.to_string()),
                    };
                    match result {
                        Ok(playlist) => self.playlist = playlist,
                        Err(error) => {
                            self.show_notice(format!("플레이리스트를 불러오지 못했습니다. {error}"))
                        }
                    }
                }
                let playing = self.playlist_playback.is_some();
                let (icon, label) = if playing {
                    ("■", "전체 재생 중지")
                } else {
                    ("▶", "전체 재생")
                };
                if list_header_button(ui, icon, label, playing || !self.playlist.is_empty())
                    .clicked()
                {
                    if playing {
                        self.stop();
                    } else {
                        self.play_playlist_from(0);
                    }
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.label(RichText::new("플레이리스트").size(13.0).strong());
                });
            });
        });
        let mut action = None;
        if self.playlist.is_empty() {
            ui.label(
                RichText::new("영상 목록에서 우클릭해 ‘리스트 추가’를 선택하세요.").color(MUTED),
            );
        } else {
            self.page = self.page.min(self.playlist.len().div_ceil(page_size) - 1);
            let start = self.page * page_size;
            let end = (start + page_size).min(self.playlist.len());
            ui.push_id("playlist-items", |ui| {
                for index in start..end {
                    let entry = &self.playlist[index];
                    let current = self
                        .playlist_playback
                        .as_ref()
                        .is_some_and(|run| run.video_id == entry.video.id);
                    let drag_id = ui.id().with(("playlist-video", &entry.video.id));
                    let dragging = ctx.is_being_dragged(drag_id);
                    let (card, drop_zone) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), LIST_ROW_HEIGHT),
                        egui::Sense::hover(),
                    );
                    let fill = if dragging {
                        HOVER
                    } else if current {
                        SELECTED
                    } else {
                        SURFACE
                    };
                    ui.painter().rect_filled(card, CORNER_RADIUS, fill);
                    let content = card.shrink(7.0);
                    let controls = egui::Rect::from_min_max(
                        egui::pos2(content.right() - 70.0, content.top()),
                        content.max,
                    );
                    let body = egui::Rect::from_min_max(
                        content.min,
                        egui::pos2(controls.left() - 6.0, content.bottom()),
                    );
                    if ui.is_rect_visible(card) {
                        let cover = egui::Rect::from_min_size(body.min, egui::vec2(74.0, 42.0));
                        ui.painter().rect_filled(cover, CORNER_RADIUS, VIDEO_BG);
                        if let Some(texture) = self.thumbnails.get(ctx, &entry.video.id) {
                            egui::Image::new((texture.id(), cover.size()))
                                .corner_radius(CORNER_RADIUS)
                                .paint_at(ui, cover);
                        }
                        let title = egui::Rect::from_min_max(
                            egui::pos2(cover.right() + 7.0, body.top() + 3.0),
                            body.max,
                        );
                        let mut labels = ui.new_child(
                            egui::UiBuilder::new()
                                .id_salt(("playlist-label", &entry.video.id))
                                .max_rect(title)
                                .layout(egui::Layout::top_down(egui::Align::LEFT)),
                        );
                        labels.set_clip_rect(ui.clip_rect().intersect(title));
                        labels.spacing_mut().item_spacing.y = 2.0;
                        labels.add(
                            egui::Label::new(RichText::new(&entry.video.title).strong()).truncate(),
                        );
                        let subtitle = if current {
                            "재생 중"
                        } else {
                            &entry.channel_title
                        };
                        labels.add(
                            egui::Label::new(RichText::new(subtitle).size(11.0).color(MUTED))
                                .truncate(),
                        );

                        let mut buttons = ui.new_child(
                            egui::UiBuilder::new()
                                .id_salt(("playlist-buttons", &entry.video.id))
                                .max_rect(controls)
                                .layout(egui::Layout::right_to_left(egui::Align::Center)),
                        );
                        buttons.set_clip_rect(ui.clip_rect().intersect(controls));
                        buttons.spacing_mut().item_spacing.x = 4.0;
                        if playlist_remove_button(&mut buttons).clicked() {
                            action = Some(PlaylistAction::Remove(index));
                        }
                        if buttons
                            .add_sized(
                                egui::vec2(20.0, 18.0),
                                egui::Button::new("▶").small().frame(false),
                            )
                            .on_hover_text("이 영상부터 목록 재생")
                            .clicked()
                        {
                            action = Some(PlaylistAction::Play(index));
                        }
                    }
                    let drag = ui
                        .interact(body, drag_id, egui::Sense::click_and_drag())
                        .on_hover_text(&entry.video.title);
                    if drag.drag_started() {
                        drag.dnd_set_drag_payload(PlaylistDrag(entry.video.id.clone()));
                    }
                    if drag.dragged() {
                        ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
                    }

                    if let Some(payload) = drop_zone.dnd_hover_payload::<PlaylistDrag>()
                        && payload.0 != entry.video.id
                        && let Some(before) = draw_insert_marker(ui, card, egui::Direction::TopDown)
                        && let Some(moved) = drop_zone.dnd_release_payload::<PlaylistDrag>()
                        && let Some(from) = self
                            .playlist
                            .iter()
                            .position(|item| item.video.id == moved.0)
                    {
                        let to = drop_index(from, index, before);
                        if from != to {
                            action = Some(PlaylistAction::Move { from, to });
                        }
                    }
                }
            });
        }
        if let Some(action) = action {
            match action {
                PlaylistAction::Play(index) => self.play_playlist_from(index),
                PlaylistAction::Move { from, to } => {
                    let mut playlist = self.playlist.clone();
                    let entry = playlist.remove(from);
                    playlist.insert(to, entry);
                    self.save_playlist(playlist);
                }
                PlaylistAction::Remove(index) => self.remove_from_playlist(index),
            }
        }
    }
}

const VIDEO_LIST_LIMIT: usize = 10;
const VIDEOS_PER_PAGE: usize = 5;
const LIST_ROW_HEIGHT: f32 = 56.0;
const MAX_RESUME_POSITIONS: usize = 50;
const WATCH_CHECKPOINT: Duration = Duration::from_secs(5);
const LIVE_REFRESH: Duration = Duration::from_secs(90);
const CONTROLS_TIMEOUT: Duration = Duration::from_millis(2800);
const CORNER_RADIUS: u8 = 3;
const BACKGROUND: Color32 = Color32::from_rgb(17, 20, 26);
const SIDEBAR: Color32 = Color32::from_rgb(22, 26, 33);
const ARCHIVE_CARD_BG: Color32 = Color32::from_rgb(47, 34, 40);
const SURFACE: Color32 = Color32::from_rgb(31, 36, 45);
const DIVIDER: Color32 = Color32::from_rgb(46, 54, 66);
const CHANNEL_CARD_BG: Color32 = Color32::from_rgb(25, 30, 38);
const CHANNEL_CARD_BORDER: Color32 = Color32::from_rgb(18, 22, 29);
const HOVER: Color32 = Color32::from_rgb(43, 51, 64);
const SELECTED: Color32 = Color32::from_rgb(37, 55, 74);
const VIDEO_BADGE_BG: Color32 = Color32::from_rgb(163, 72, 88);
const LIVE_INDICATOR: Color32 = Color32::from_rgb(218, 142, 153);
const LIVE_TEXT: Color32 = Color32::from_rgb(255, 132, 145);
const LIVE_BG: Color32 = Color32::from_rgb(51, 32, 40);
const VIDEO_BG: Color32 = Color32::from_rgb(10, 12, 16);
const ACCENT: Color32 = Color32::from_rgb(148, 199, 255);
const TEXT: Color32 = Color32::from_rgb(235, 239, 246);
const MUTED: Color32 = Color32::from_rgb(163, 175, 192);
const UV: egui::Rect = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0));

fn list_header_button(ui: &mut egui::Ui, icon: &str, label: &str, enabled: bool) -> egui::Response {
    let response = ui
        .scope(|ui| {
            ui.spacing_mut().button_padding.x = 4.0;
            ui.add_enabled_ui(enabled, |ui| {
                ui.add_sized(
                    [23.0, 22.0],
                    egui::Button::new(RichText::new(icon).size(16.0)).stroke(egui::Stroke::NONE),
                )
            })
            .inner
        })
        .inner;
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    response.on_hover_text(label)
}

fn playlist_remove_button(ui: &mut egui::Ui) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(20.0, 18.0), egui::Sense::click());
    let visuals = ui.style().interact(&response);
    let painter = ui.painter();
    painter.rect_filled(rect, visuals.corner_radius, visuals.weak_bg_fill);

    let center = rect.center();
    let stroke = egui::Stroke::new(1.2_f32, visuals.fg_stroke.color);
    painter.line_segment(
        [
            center + egui::vec2(-5.0, -3.0),
            center + egui::vec2(5.0, -3.0),
        ],
        stroke,
    );
    painter.line_segment(
        [
            center + egui::vec2(-2.0, -5.0),
            center + egui::vec2(2.0, -5.0),
        ],
        stroke,
    );
    painter.line(
        vec![
            center + egui::vec2(-3.5, -1.5),
            center + egui::vec2(-2.5, 5.0),
            center + egui::vec2(2.5, 5.0),
            center + egui::vec2(3.5, -1.5),
        ],
        stroke,
    );
    let label = "플레이리스트에서 삭제";
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
    response.on_hover_text(label)
}

fn folder_sort_button(ui: &mut egui::Ui) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(30.0, 24.0), egui::Sense::click());
    let visuals = ui.style().interact(&response);
    let painter = ui.painter();
    painter.rect_filled(rect, visuals.corner_radius, visuals.weak_bg_fill);

    let center = rect.center();
    let stroke = egui::Stroke::new(1.2_f32, TEXT);
    for (y, right) in [(-5.0, 1.0), (0.0, -1.0), (5.0, -3.0)] {
        painter.line_segment(
            [center + egui::vec2(-7.0, y), center + egui::vec2(right, y)],
            stroke,
        );
    }
    let arrow_tip = center + egui::vec2(5.0, 5.0);
    painter.line_segment([center + egui::vec2(5.0, -5.0), arrow_tip], stroke);
    painter.line(
        vec![
            arrow_tip + egui::vec2(-3.0, -3.0),
            arrow_tip,
            arrow_tip + egui::vec2(3.0, -3.0),
        ],
        stroke,
    );
    response
        .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "폴더 순 정리"));
    response
        .on_hover_text("폴더 순 정리\n폴더 탭 순서로 정리하고 폴더 밖 채널은 맨 뒤에 배치합니다")
}

fn library_save_button(ui: &mut egui::Ui) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(30.0, 24.0), egui::Sense::click());
    let visuals = ui.style().interact(&response);
    ui.painter()
        .rect_filled(rect, visuals.corner_radius, visuals.weak_bg_fill);
    let icon = egui::Rect::from_center_size(rect.center(), egui::Vec2::splat(14.0));
    let stroke = egui::Stroke::new(1.2_f32, TEXT);
    ui.painter()
        .rect_stroke(icon, 2.0, stroke, egui::StrokeKind::Inside);
    let slot = egui::Rect::from_min_size(icon.min + egui::vec2(3.5, 0.7), egui::vec2(6.0, 4.0));
    ui.painter()
        .rect_stroke(slot, 1.0, stroke, egui::StrokeKind::Inside);
    let label = egui::Rect::from_min_size(icon.min + egui::vec2(3.0, 8.0), egui::vec2(8.0, 5.2));
    ui.painter()
        .rect_stroke(label, 1.0, stroke, egui::StrokeKind::Inside);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "채널 JSON"));
    response.on_hover_text("채널 JSON 내보내기·불러오기")
}

fn channel_dialog(id: &'static str) -> egui::Modal {
    egui::Modal::new(egui::Id::new(id))
        .backdrop_color(Color32::from_black_alpha(154))
        .frame(
            egui::Frame::new()
                .fill(SIDEBAR)
                .corner_radius(CORNER_RADIUS)
                .inner_margin(egui::Margin::same(22))
                .stroke(egui::Stroke::new(1.0_f32, HOVER)),
        )
}

fn channel_folder_picker(
    ui: &mut egui::Ui,
    width: f32,
    folders: &[String],
    folder: &mut Option<String>,
    allow_no_folder: bool,
) {
    if folder.as_ref().is_some_and(|name| !folders.contains(name)) {
        *folder = None;
    }
    let empty_label = if allow_no_folder {
        "폴더 밖"
    } else {
        "폴더 선택"
    };
    egui::ComboBox::from_id_salt("channel-folder-picker")
        .selected_text(folder.as_deref().unwrap_or(empty_label))
        .width(width)
        .show_ui(ui, |ui| {
            if allow_no_folder {
                ui.selectable_value(folder, None, "폴더 밖");
            }
            for name in folders {
                ui.selectable_value(folder, Some(name.clone()), name);
            }
        });
}

fn playback_button(ui: &mut egui::Ui, paused: bool, finished: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(34.0, 27.0), egui::Sense::click());
    if response.hovered() {
        ui.painter()
            .rect_filled(rect, CORNER_RADIUS, Color32::from_white_alpha(36));
    }
    let label = if finished {
        "다시 재생"
    } else if paused {
        "재생"
    } else {
        "일시정지"
    };
    if paused || finished {
        triangle(ui, rect.center(), 7.0, TEXT);
    } else {
        for offset in [-3.0, 3.0] {
            let bar = egui::Rect::from_center_size(
                rect.center() + egui::vec2(offset, 0.0),
                egui::vec2(3.0, 14.0),
            );
            ui.painter().rect_filled(bar, 1.0, TEXT);
        }
    }
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
    response.on_hover_text(format!("{label} (Space)"))
}

fn quality_label(quality: Option<u16>) -> String {
    match quality {
        None => "자동".into(),
        Some(2160) => "4K (2160p)".into(),
        Some(height) => format!("{height}p"),
    }
}

fn fullscreen_button(ui: &mut egui::Ui, view: VideoView) -> egui::Response {
    let fullscreen = view == VideoView::Fullscreen;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(34.0, 27.0), egui::Sense::click());
    if response.hovered() {
        ui.painter()
            .rect_filled(rect, CORNER_RADIUS, Color32::from_white_alpha(36));
    }
    let stroke = egui::Stroke::new(1.7_f32, TEXT);
    let sign = if fullscreen { -1.0 } else { 1.0 };
    let radius = if fullscreen { 3.0 } else { 7.0 };
    for (x, y) in [(-1.0, -1.0), (-1.0, 1.0), (1.0, -1.0), (1.0, 1.0)] {
        let corner = rect.center() + egui::vec2(x, y) * radius;
        let horizontal = corner - egui::vec2(x * sign * 4.0, 0.0);
        let vertical = corner - egui::vec2(0.0, y * sign * 4.0);
        ui.painter().add(egui::Shape::line(
            vec![horizontal, corner, vertical],
            stroke,
        ));
    }
    response.on_hover_text(match view {
        VideoView::Normal => "창 안에서 영상 확대 (F)",
        VideoView::Window => "시스템 전체 화면 (F)",
        VideoView::Fullscreen => "기본 화면으로 돌아가기 (F / Esc)",
    })
}

fn fit_rect(source: [usize; 2], area: egui::Rect) -> egui::Rect {
    let source = egui::vec2(source[0] as f32, source[1] as f32);
    let scale = (area.width() / source.x).min(area.height() / source.y);
    egui::Rect::from_center_size(area.center(), source * scale)
}

fn clock(seconds: u64) -> String {
    if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}

fn triangle(ui: &egui::Ui, center: egui::Pos2, size: f32, color: Color32) {
    ui.painter().add(egui::Shape::convex_polygon(
        vec![
            center + egui::vec2(-size * 0.55, -size),
            center + egui::vec2(size, 0.0),
            center + egui::vec2(-size * 0.55, size),
        ],
        color,
        egui::Stroke::NONE,
    ));
}

fn live_badge(painter: &egui::Painter, position: egui::Pos2) {
    let label = painter.layout_no_wrap(
        "라이브".to_owned(),
        egui::FontId::proportional(12.0),
        Color32::WHITE,
    );
    let rect = egui::Rect::from_min_size(position, label.size() + egui::vec2(24.0, 7.0));
    painter.rect_filled(rect, CORNER_RADIUS, VIDEO_BADGE_BG);
    painter.circle_filled(
        egui::pos2(rect.min.x + 9.0, rect.center().y),
        2.5,
        Color32::WHITE,
    );
    painter.galley(position + egui::vec2(17.0, 3.0), label, Color32::WHITE);
}

fn drop_index(source: usize, target: usize, before: bool) -> usize {
    let boundary = target + usize::from(!before);
    boundary - usize::from(source < boundary)
}

fn draw_insert_marker(ui: &egui::Ui, rect: egui::Rect, direction: egui::Direction) -> Option<bool> {
    let pointer = ui.input(|input| input.pointer.interact_pos())?;
    let (before, line) = if direction.is_horizontal() {
        let before = pointer.x < rect.center().x;
        let x = if before { rect.left() } else { rect.right() };
        (
            before,
            [
                egui::pos2(x, rect.top() + 3.0),
                egui::pos2(x, rect.bottom() - 3.0),
            ],
        )
    } else {
        let before = pointer.y < rect.center().y;
        let y = if before { rect.top() } else { rect.bottom() };
        (
            before,
            [
                egui::pos2(rect.left() + 3.0, y),
                egui::pos2(rect.right() - 3.0, y),
            ],
        )
    };
    ui.painter()
        .line_segment(line, egui::Stroke::new(3.0_f32, ACCENT));
    Some(before)
}

fn folder_tab_button(
    ui: &mut egui::Ui,
    title: &str,
    selected: bool,
    live: bool,
    draggable: bool,
) -> egui::Response {
    let color = if selected { TEXT } else { MUTED };
    let font = egui::FontId::proportional(13.0);
    let label = ui
        .painter()
        .layout_no_wrap(title.to_owned(), font.clone(), color);
    let add_tab = !draggable && title == "+";
    let width = if add_tab {
        29.0
    } else {
        (label.size().x + if live { 38.0 } else { 26.0 }).clamp(58.0, 210.0)
    };
    let sense = if draggable {
        egui::Sense::click_and_drag()
    } else {
        egui::Sense::click()
    };
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 31.0), sense);
    let rect = if add_tab {
        rect.translate(egui::vec2(0.0, -2.0))
    } else {
        rect
    };
    let fill = if selected {
        SELECTED
    } else if response.hovered() || response.dragged() {
        HOVER
    } else if add_tab {
        CHANNEL_CARD_BG
    } else {
        Color32::TRANSPARENT
    };
    let corners = egui::CornerRadius {
        nw: CORNER_RADIUS,
        ne: CORNER_RADIUS,
        sw: 0,
        se: 0,
    };
    let mut background = rect;
    if add_tab {
        background.max.y -= 1.0;
    }
    ui.painter().rect_filled(background, corners, fill);
    let mut job = egui::text::LayoutJob::simple(
        title.to_owned(),
        font,
        color,
        width
            - if add_tab {
                0.0
            } else if live {
                36.0
            } else {
                22.0
            },
    );
    job.wrap.max_rows = 1;
    let label = ui.painter().layout_job(job);
    let mut position = rect.center() - label.size() / 2.0;
    if live {
        let radius = 3.0;
        let gap = 5.0;
        position.x += (2.0 * radius + gap) / 2.0;
        ui.painter().circle_filled(
            egui::pos2(position.x - gap - radius, rect.center().y),
            radius,
            LIVE_INDICATOR,
        );
    }
    ui.painter().galley(position, label, color);
    let tooltip = if live {
        format!("{title} · 라이브 방송 중")
    } else {
        title.to_owned()
    };
    response.on_hover_text(if draggable {
        format!("{tooltip}\n끌어서 폴더 순서 변경")
    } else {
        tooltip
    })
}

fn channel_row(
    ui: &mut egui::Ui,
    channel: &Channel,
    selected: bool,
    thumbnails: &mut Thumbnails,
    width: f32,
) -> (bool, bool, Option<ChannelDrop>) {
    let (rect, drop_zone) = ui.allocate_exact_size(egui::vec2(width, 44.0), egui::Sense::hover());
    let settings = egui::Rect::from_center_size(
        rect.right_center() - egui::vec2(17.0, 0.0),
        egui::Vec2::splat(28.0),
    );
    let select_rect =
        egui::Rect::from_min_max(rect.min, egui::pos2(settings.left(), rect.bottom()));
    let response = ui.interact(
        select_rect,
        ui.id().with(("select-channel", &channel.url)),
        egui::Sense::click_and_drag(),
    );
    let gear = ui.interact(
        settings,
        ui.id().with(("edit-channel", &channel.url)),
        egui::Sense::click(),
    );
    if response.drag_started() {
        response.dnd_set_drag_payload(ChannelDrag(channel.url.clone()));
    }
    if response.dragged() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
    }
    let live = channel.videos.iter().any(|video| video.live);
    let fill = if response.dragged() {
        HOVER
    } else if selected {
        SELECTED
    } else if response.hovered() || gear.hovered() {
        HOVER
    } else {
        CHANNEL_CARD_BG
    };
    let border = if selected {
        ACCENT
    } else {
        CHANNEL_CARD_BORDER
    };
    ui.painter().rect(
        rect,
        CORNER_RADIUS,
        fill,
        egui::Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    let title = channel.display_title();
    let color = if selected { ACCENT } else { TEXT };
    let avatar_rect = egui::Rect::from_center_size(
        rect.left_center() + egui::vec2(23.0, 0.0),
        egui::Vec2::splat(30.0),
    );
    if ui.is_rect_visible(avatar_rect) {
        let avatar = channel
            .avatar
            .as_deref()
            .and_then(|url| thumbnails.avatar(ui.ctx(), url));
        paint_channel_avatar(ui, avatar_rect, title, avatar);
    }
    let width = (select_rect.width() - if live { 108.0 } else { 52.0 }).max(0.0);
    let mut job = egui::text::LayoutJob::simple(
        title.to_owned(),
        egui::FontId::proportional(13.0),
        color,
        width,
    );
    job.wrap.max_rows = 1;
    let galley = ui.painter().layout_job(job);
    ui.painter().galley(
        rect.left_center() + egui::vec2(45.0, -galley.size().y / 2.0),
        galley,
        color,
    );
    if live {
        live_badge(
            ui.painter(),
            egui::pos2(select_rect.right() - 63.0, rect.center().y - 10.0),
        );
    }
    if gear.hovered() {
        ui.painter().rect_filled(settings, CORNER_RADIUS, HOVER);
    }
    let center = settings.center();
    let stroke = egui::Stroke::new(1.5_f32, if gear.hovered() { TEXT } else { MUTED });
    ui.painter().circle_stroke(center, 5.0, stroke);
    ui.painter().circle_filled(center, 1.4, stroke.color);
    for direction in 0..8 {
        let angle = direction as f32 * std::f32::consts::FRAC_PI_4;
        let unit = egui::vec2(angle.cos(), angle.sin());
        ui.painter()
            .line_segment([center + unit * 5.2, center + unit * 7.7], stroke);
    }
    let mut dropped = None;
    if let Some(payload) = drop_zone.dnd_hover_payload::<ChannelDrag>()
        && payload.0 != channel.url
        && let Some(before) = draw_insert_marker(ui, rect, egui::Direction::LeftToRight)
        && let Some(payload) = drop_zone.dnd_release_payload::<ChannelDrag>()
    {
        dropped = Some(ChannelDrop {
            source: payload.0.clone(),
            before,
        });
    }
    (
        response.clicked(),
        gear.on_hover_text("채널 설정").clicked(),
        dropped,
    )
}

fn paint_channel_avatar(
    ui: &egui::Ui,
    rect: egui::Rect,
    title: &str,
    avatar: Option<&egui::TextureHandle>,
) {
    let radius = rect.width() / 2.0;
    if let Some(texture) = avatar {
        egui::Image::new((texture.id(), rect.size()))
            .corner_radius(radius.round() as u8)
            .paint_at(ui, rect);
    } else {
        ui.painter().circle_filled(rect.center(), radius, HOVER);
        if let Some(initial) = title.chars().next() {
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                initial,
                egui::FontId::proportional(radius * 0.9),
                ACCENT,
            );
        }
    }
}

fn video_card(
    ui: &egui::Ui,
    rect: egui::Rect,
    video: &Video,
    texture: Option<&egui::TextureHandle>,
    current: bool,
    hovered: bool,
    is_new: bool,
    archive: bool,
) {
    let painter = ui.painter();
    let cover_height = rect.height() - 8.0;
    let cover = egui::Rect::from_min_size(
        rect.min + egui::vec2(4.0, 4.0),
        egui::vec2(cover_height * 16.0 / 9.0, cover_height),
    );
    let fill = if current {
        SELECTED
    } else if hovered {
        HOVER
    } else if video.live {
        LIVE_BG
    } else if archive {
        ARCHIVE_CARD_BG
    } else {
        SURFACE
    };
    painter.rect(
        rect,
        CORNER_RADIUS,
        fill,
        egui::Stroke::new(1.0_f32, if current { ACCENT } else { DIVIDER }),
        egui::StrokeKind::Inside,
    );
    painter.rect_filled(cover, CORNER_RADIUS, VIDEO_BG);
    if let Some(texture) = texture {
        egui::Image::new((texture.id(), cover.size()))
            .corner_radius(CORNER_RADIUS)
            .paint_at(ui, cover);
    }
    if current || hovered || texture.is_none() {
        painter.circle_filled(cover.center(), 17.0, Color32::from_black_alpha(190));
        triangle(ui, cover.center(), 6.0, if current { ACCENT } else { TEXT });
    }
    if video.live {
        live_badge(painter, cover.min + egui::vec2(4.0, 4.0));
    } else if let Some(duration) = video.duration {
        let galley =
            painter.layout_no_wrap(clock(duration), egui::FontId::proportional(12.0), TEXT);
        let size = galley.size() + egui::vec2(10.0, 5.0);
        let badge = egui::Rect::from_min_size(cover.max - egui::vec2(7.0, 7.0) - size, size);
        painter.rect_filled(badge, CORNER_RADIUS, Color32::from_black_alpha(220));
        painter.galley(badge.min + egui::vec2(5.0, 2.0), galley, TEXT);
    }
    if is_new && !video.live {
        let badge =
            egui::Rect::from_min_size(cover.min + egui::vec2(4.0, 4.0), egui::vec2(32.0, 15.0));
        painter.rect_filled(badge, CORNER_RADIUS, VIDEO_BADGE_BG);
        painter.text(
            badge.center(),
            egui::Align2::CENTER_CENTER,
            "NEW",
            egui::FontId::proportional(10.0),
            Color32::WHITE,
        );
    }
    let title = egui::Rect::from_min_max(
        egui::pos2(cover.max.x + 9.0, rect.min.y),
        rect.max - egui::vec2(8.0, 0.0),
    );
    let mut job = egui::text::LayoutJob::simple(
        video.title.clone(),
        egui::FontId::proportional(13.0),
        if current { ACCENT } else { TEXT },
        title.width(),
    );
    job.wrap.max_rows = 2;
    job.break_on_newline = false;
    let galley = painter.layout_job(job);
    painter.galley(
        title.left_center() - egui::vec2(0.0, galley.size().y / 2.0),
        galley,
        TEXT,
    );
}

impl Drop for MyTube {
    fn drop(&mut self) {
        self.remember_playback();
    }
}

impl eframe::App for MyTube {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.poll(ctx);
        let dialog_open = self.add_channel.is_some()
            || self.channel_editor.is_some()
            || self.folder_editor.is_some()
            || self.library_dialog_open;
        let escape = ctx.input(|input| input.key_pressed(Key::Escape));
        if dialog_open && escape && !egui::Popup::is_any_open(ctx) {
            self.add_channel = None;
            self.channel_editor = None;
            self.folder_editor = None;
            self.library_dialog_open = false;
        } else if self.video_view != VideoView::Normal && escape {
            self.set_video_view(ctx, VideoView::Normal);
        } else if !dialog_open {
            let toggle_fullscreen = ctx.input(|input| {
                input.key_pressed(Key::F11)
                    || (input.key_pressed(Key::F)
                        && !input.modifiers.command
                        && !input.modifiers.alt)
            });
            if toggle_fullscreen && (self.video_view != VideoView::Normal || self.video.is_some()) {
                self.set_video_view(ctx, self.video_view.next());
            }
            if let Some(player) = &self.player
                && self.video.is_some()
                && !egui::Popup::is_any_open(ctx)
            {
                let focus = ctx.memory(|memory| memory.focused());
                if !focus.is_some_and(|id| egui::TextEdit::load_state(ctx, id).is_some()) {
                    let steps = ctx.input_mut(|input| {
                        if input.modifiers != egui::Modifiers::NONE {
                            return 0;
                        }
                        let forward =
                            input.count_and_consume_key(egui::Modifiers::NONE, Key::ArrowRight);
                        let back =
                            input.count_and_consume_key(egui::Modifiers::NONE, Key::ArrowLeft);
                        forward as i64 - back as i64
                    });
                    if steps != 0 && player.seek_relative(10 * steps) {
                        self.seek_preview = None;
                        self.controls_activity = Instant::now();
                    }
                }
            }
            if !ctx.wants_keyboard_input() {
                if self.video.is_some() && ctx.input(|input| input.key_pressed(Key::Space)) {
                    self.toggle_playback();
                }
                if ctx.input(|input| input.key_pressed(Key::PageUp)) {
                    self.switch(ctx, -1);
                }
                if ctx.input(|input| input.key_pressed(Key::PageDown)) {
                    self.switch(ctx, 1);
                }
                if escape {
                    self.stop();
                }
            }
        }
        if self.video_view != VideoView::Normal {
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(VIDEO_BG))
                .show(ctx, |ui| self.video_panel(ui));
            self.notice_overlay(ctx);
            if self.video_view == VideoView::Fullscreen {
                let pointer_active = ctx.input(|input| {
                    input.pointer.any_down()
                        || input.events.iter().any(|event| {
                            matches!(
                                event,
                                egui::Event::PointerMoved(_)
                                    | egui::Event::PointerButton { .. }
                                    | egui::Event::MouseWheel { .. }
                            )
                        })
                });
                if pointer_active {
                    self.fullscreen_pointer_activity = Instant::now();
                }
                let remaining = Duration::from_secs(3)
                    .saturating_sub(self.fullscreen_pointer_activity.elapsed());
                if remaining.is_zero() {
                    ctx.set_cursor_icon(egui::CursorIcon::None);
                } else {
                    ctx.request_repaint_after(remaining);
                }
            }
            return;
        }
        let workspace_height = ctx.available_rect().height();
        egui::TopBottomPanel::bottom("channel-library")
            .default_height(workspace_height * 0.40)
            .height_range(112.0..=(workspace_height - 150.0).max(112.0))
            .resizable(true)
            .show_separator_line(false)
            .frame(egui::Frame::new().fill(SURFACE).inner_margin(egui::Margin {
                left: 13,
                right: 13,
                top: 4,
                bottom: 8,
            }))
            .show(ctx, |ui| {
                ui.set_min_height(ui.available_height());
                let grip = ui.max_rect().center_top() - egui::vec2(0.0, 2.0);
                ui.painter().rect_filled(
                    egui::Rect::from_center_size(grip, egui::vec2(32.0, 1.5)),
                    2.0,
                    MUTED,
                );
                self.channel_library(ctx, ui);
            });
        let workspace = ctx.available_rect();
        if self.video_list_open {
            let width = workspace.width();
            let list_width = (width * 0.30).clamp(280.0, 386.0);
            egui::SidePanel::right("video-list")
                .default_width(list_width)
                .width_range(266.0..=(width * 0.56).max(266.0))
                .resizable(true)
                .frame(
                    egui::Frame::new()
                        .fill(SIDEBAR)
                        .inner_margin(egui::Margin::symmetric(10, 8)),
                )
                .show(ctx, |ui| {
                    ui.set_min_width(ui.available_width());
                    let rect = ui.available_rect_before_wrap();
                    let mut content = ui.new_child(
                        egui::UiBuilder::new()
                            .id_salt("video-panel-content")
                            .max_rect(rect),
                    );
                    content.set_clip_rect(ui.clip_rect().intersect(rect));
                    self.video_list(ctx, &mut content);
                });
        }
        let video_edge = ctx.available_rect().right();
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BACKGROUND)
                    .inner_margin(egui::Margin::symmetric(12, 10)),
            )
            .show(ctx, |ui| self.video_panel(ui));
        let (arrow, tooltip) = if self.video_list_open {
            (">", "영상 목록 접기")
        } else {
            ("<", "영상 목록 펼치기")
        };
        let tab_size = egui::vec2(14.0, 64.0);
        if egui::Area::new(egui::Id::new("video-list-edge-tab"))
            .order(egui::Order::Foreground)
            .fixed_pos(egui::pos2(
                video_edge - tab_size.x,
                workspace.center().y - tab_size.y / 2.0,
            ))
            .show(ctx, |ui| {
                ui.spacing_mut().button_padding.x = 1.0;
                ui.add_sized(
                    tab_size,
                    egui::Button::new(RichText::new(arrow).color(TEXT))
                        .fill(SIDEBAR)
                        .stroke(egui::Stroke::new(1.0_f32, DIVIDER))
                        .corner_radius(egui::CornerRadius {
                            nw: 8,
                            sw: 8,
                            ne: 0,
                            se: 0,
                        }),
                )
                .on_hover_text(tooltip)
                .clicked()
            })
            .inner
        {
            self.video_list_open = !self.video_list_open;
            ctx.request_repaint();
        }
        self.channel_add_dialog(ctx);
        self.channel_edit_dialog(ctx);
        self.folder_dialog(ctx);
        self.library_dialog(ctx);
        self.notice_overlay(ctx);
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1080.0, 770.0])
            .with_min_inner_size([750.0, 525.0])
            .with_app_id("io.github.mytube"),
        ..Default::default()
    };
    eframe::run_native(
        "MyTube",
        options,
        Box::new(|cc| Ok(Box::new(MyTube::new(&cc.egui_ctx)))),
    )
}

#[cfg(test)]
mod tests {
    use super::{MAX_RESUME_POSITIONS, WatchHistory};

    #[test]
    fn legacy_resume_positions_are_still_readable() {
        let mut history: WatchHistory =
            serde_json::from_str(r#"{"positions":{"old-video":42.5}}"#).unwrap();

        history.normalize_positions();

        assert_eq!(history.positions.get("old-video"), Some(&42.5));
        assert_eq!(
            history.position_order.front().map(String::as_str),
            Some("old-video")
        );
    }

    #[test]
    fn resume_positions_evict_the_least_recently_used_entry() {
        let mut history = WatchHistory::default();
        for index in 0..MAX_RESUME_POSITIONS {
            history.remember_position(&index.to_string(), 42.0);
        }

        assert!(history.remember_position("0", 42.0));
        history.remember_position("new-video", 30.0);

        assert_eq!(history.positions.len(), MAX_RESUME_POSITIONS);
        assert_eq!(history.positions.get("0"), Some(&42.0));
        assert!(!history.positions.contains_key("1"));
        assert!(history.forget_position("new-video"));
        assert!(!history.position_order.iter().any(|id| id == "new-video"));
    }
}
