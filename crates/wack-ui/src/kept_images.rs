//! Giving back the GPU memory of pictures the app stops keeping.
//!
//! GPUI copies a picture into the window's texture atlas the first time it is painted and keeps
//! that copy until `drop_image` is called for it: dropping the last `Arc<RenderImage>` frees the
//! pixels in memory but never the GPU copy, and an `img(path)` with no cache of its own is kept by
//! GPUI's asset cache for the life of the app. So:
//! - every cache of decoded pictures (`pictures.rs`, `backdrop.rs`, `ring.rs`) hands what it
//!   evicts to [`release`];
//! - pictures loaded by path that come and go load through a [`KeptImages`] cache that keeps the
//!   most recently drawn and releases the rest: [`Canvas`] for canvas renders (each revision is a
//!   new file) and their thumbnails, [`Backdrops`] for backdrop pictures drawn straight from disk.
//!
//! Invariants:
//! - A release is deferred until no window is drawing, so it reaches every window, the one being
//!   drawn included. A released picture still on screen is simply uploaded again when next
//!   painted (no view here reuses an earlier frame's paint).
//! - [`KeptImages`] touches a picture every time it is drawn, so what is on screen is never what
//!   it evicts while fewer than its capacity are drawn at once.

use futures::FutureExt as _;
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

use gpui::{
    AnyImageCache, App, AppContext as _, Asset as _, AssetLogger, Entity, Global, ImageAssetLoader, ImageCache,
    ImageCacheError, ImageCacheItem, ImageCacheProvider, RenderImage, Resource, Window,
};

/// How many canvas pictures [`Canvas`] keeps: more than a board shows at once.
const CANVAS_KEPT: usize = 48;
/// How many backdrop pictures [`Backdrops`] keeps: the one in use and a few recent ones.
const BACKDROPS_KEPT: usize = 3;

/// Frees `image`'s copy on the GPU in every window, once no window is drawing.
pub fn release(image: Arc<RenderImage>, cx: &mut App) {
    cx.defer(move |cx| cx.drop_image(image, None));
}

/// The cache for canvas renders and their thumbnails, for `img(..).image_cache(..)`.
pub fn canvas(cx: &mut App) -> Entity<KeptImages> {
    cache(|caches| &mut caches.canvas, CANVAS_KEPT, cx)
}

/// [`canvas`] for where no `cx` is at hand: `image_cache(Canvas)` around the `img`s.
pub struct Canvas;

impl ImageCacheProvider for Canvas {
    fn provide(&mut self, _: &mut Window, cx: &mut App) -> AnyImageCache {
        canvas(cx).into()
    }
}

/// The cache for backdrop pictures drawn from their files: `image_cache(Backdrops)`.
pub struct Backdrops;

impl ImageCacheProvider for Backdrops {
    fn provide(&mut self, _: &mut Window, cx: &mut App) -> AnyImageCache {
        cache(|caches| &mut caches.backdrops, BACKDROPS_KEPT, cx).into()
    }
}

#[derive(Default)]
struct Caches {
    canvas: Option<Entity<KeptImages>>,
    backdrops: Option<Entity<KeptImages>>,
}

impl Global for Caches {}

fn cache(pick: fn(&mut Caches) -> &mut Option<Entity<KeptImages>>, capacity: usize, cx: &mut App) -> Entity<KeptImages> {
    if let Some(cache) = pick(cx.default_global::<Caches>()).clone() {
        return cache;
    }
    let cache = cx.new(|_| KeptImages::new(capacity));
    *pick(cx.default_global::<Caches>()) = Some(cache.clone());
    cache
}

/// An image cache that keeps the `capacity` most recently drawn pictures and releases the rest.
pub struct KeptImages {
    capacity: usize,
    items: HashMap<u64, ImageCacheItem>,
    /// Least recently drawn first.
    order: VecDeque<u64>,
}

impl KeptImages {
    pub fn new(capacity: usize) -> Self {
        Self { capacity: capacity.max(1), items: HashMap::new(), order: VecDeque::new() }
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn drain_images(&mut self) -> Vec<Arc<RenderImage>> {
        self.order.clear();
        self.items
            .drain()
            .filter_map(|(_, mut item)| match item.get() {
                Some(Ok(image)) => Some(image),
                _ => None,
            })
            .collect()
    }
}

/// `(canvas_count, canvas_cap, backdrops_count, backdrops_cap)` for Developer diagnostics.
pub fn stats(cx: &App) -> (usize, usize, usize, usize) {
    let Some(caches) = cx.try_global::<Caches>() else {
        return (0, CANVAS_KEPT, 0, BACKDROPS_KEPT);
    };
    let canvas = caches.canvas.as_ref().map_or(0, |c| c.read(cx).len());
    let backdrops = caches.backdrops.as_ref().map_or(0, |c| c.read(cx).len());
    (canvas, CANVAS_KEPT, backdrops, BACKDROPS_KEPT)
}

/// Releases every cached canvas and backdrop image from the GPU atlas.
pub fn clear_all(cx: &mut App) -> usize {
    let (canvas, backdrops) = match cx.try_global::<Caches>() {
        Some(caches) => (caches.canvas.clone(), caches.backdrops.clone()),
        None => return 0,
    };
    let mut freed = Vec::new();
    if let Some(cache) = canvas {
        freed.extend(cache.update(cx, |cache, _| cache.drain_images()));
    }
    if let Some(cache) = backdrops {
        freed.extend(cache.update(cx, |cache, _| cache.drain_images()));
    }
    let count = freed.len();
    for image in freed {
        release(image, cx);
    }
    count
}

impl ImageCache for KeptImages {
    fn load(&mut self, resource: &Resource, window: &mut Window, cx: &mut App) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        let key = gpui::hash(resource);
        if let Some(item) = self.items.get_mut(&key) {
            if let Some(at) = self.order.iter().position(|kept| *kept == key) {
                self.order.remove(at);
            }
            self.order.push_back(key);
            return item.get();
        }
        let loading = AssetLogger::<ImageAssetLoader>::load(resource.clone(), cx);
        let task = cx.background_executor().spawn(loading).shared();
        self.items.insert(key, ImageCacheItem::Loading(task.clone()));
        self.order.push_back(key);
        while self.order.len() > self.capacity {
            let Some(oldest) = self.order.pop_front() else { break };
            if let Some(mut item) = self.items.remove(&oldest)
                && let Some(Ok(image)) = item.get()
            {
                release(image, cx);
            }
        }
        let view = window.current_view();
        window
            .spawn(cx, async move |cx| {
                let _ = task.await;
                cx.on_next_frame(move |_, cx| cx.notify(view));
            })
            .detach();
        None
    }
}
