use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};
use std::{
    collections::{HashMap, HashSet},
    io::Cursor,
    process::Command,
    sync::mpsc::{self, Receiver, Sender},
    thread,
};

const MAX_DOWNLOADS: usize = 4;
const MAX_CACHE: usize = 48;

struct Thumbnail {
    texture: Option<TextureHandle>,
    used_at: u64,
}

type Download = (String, Option<ColorImage>);

pub struct Thumbnails {
    items: HashMap<String, Thumbnail>,
    pending: HashSet<String>,
    accesses: u64,
    incoming: Receiver<Download>,
    sender: Sender<Download>,
}

impl Default for Thumbnails {
    fn default() -> Self {
        let (sender, incoming) = mpsc::channel();
        Self {
            items: HashMap::new(),
            pending: HashSet::new(),
            accesses: 0,
            incoming,
            sender,
        }
    }
}

impl Thumbnails {
    pub fn poll(&mut self, ctx: &egui::Context) {
        while let Ok((id, image)) = self.incoming.try_recv() {
            self.pending.remove(&id);
            if self.items.len() >= MAX_CACHE
                && let Some((old, _)) = self.items.iter().min_by_key(|(_, item)| item.used_at)
            {
                let old = old.clone();
                self.items.remove(&old);
            }
            self.items.insert(
                id.clone(),
                Thumbnail {
                    texture: image.map(|image| ctx.load_texture(id, image, TextureOptions::LINEAR)),
                    used_at: self.accesses,
                },
            );
        }
    }

    pub fn get(&mut self, ctx: &egui::Context, id: &str) -> Option<&TextureHandle> {
        if !valid_id(id) {
            return None;
        }
        self.get_image(
            ctx,
            format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg"),
            [224, 126],
        )
    }

    pub fn avatar(&mut self, ctx: &egui::Context, url: &str) -> Option<&TextureHandle> {
        let mut url = url::Url::parse(url).ok()?;
        if url.scheme() != "https"
            || !matches!(
                url.host_str(),
                Some("yt3.googleusercontent.com" | "yt3.ggpht.com")
            )
            || !url.username().is_empty()
            || url.password().is_some()
            || url.port().is_some()
        {
            return None;
        }
        let path = url.path().split('=').next()?.to_owned();
        url.set_path(&format!("{path}=s64-c-k-c"));
        self.get_image(ctx, url.into(), [64, 64])
    }

    fn get_image(
        &mut self,
        ctx: &egui::Context,
        url: String,
        size: [u32; 2],
    ) -> Option<&TextureHandle> {
        self.accesses += 1;
        if !self.items.contains_key(&url)
            && self.pending.len() < MAX_DOWNLOADS
            && self.pending.insert(url.clone())
        {
            let key = url.clone();
            let sender = self.sender.clone();
            let ctx = ctx.clone();
            thread::spawn(move || {
                let image = download(&key, size);
                let _ = sender.send((key, image));
                ctx.request_repaint();
            });
        }
        let item = self.items.get_mut(&url)?;
        item.used_at = self.accesses;
        item.texture.as_ref()
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn download(url: &str, size: [u32; 2]) -> Option<ColorImage> {
    let output = Command::new("curl")
        .args([
            "-q",
            "--fail",
            "--proto",
            "=https",
            "--silent",
            "--max-time",
            "8",
            "--max-filesize",
            "1000000",
            "--",
            url,
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let mut reader = image::ImageReader::new(Cursor::new(output.stdout))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    reader.limits(limits);
    let image = reader.decode().ok()?.thumbnail(size[0], size[1]).to_rgb8();
    Some(ColorImage::from_rgb(
        [image.width() as usize, image.height() as usize],
        image.as_raw(),
    ))
}
