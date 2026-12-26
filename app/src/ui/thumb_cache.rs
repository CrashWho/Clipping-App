//! Cache delle miniature della finestra: tiene le ultime `CAP` immagini usate
//! e libera le altre, così scorrere una libreria grande non riempie la RAM.
//! Muore con la finestra e libera tutto.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use futures::FutureExt;
use gpui::{
    App, AppContext, Asset, AssetLogger, Entity, ImageAssetLoader, ImageCache, ImageCacheError,
    ImageCacheItem, RenderImage, Resource, Window, hash,
};

/// Miniature tenute in memoria (960×540, circa 2 MB l'una).
const CAP: usize = 60;

pub struct ThumbCache {
    items: HashMap<u64, ImageCacheItem>,
    /// Dal meno al più recente.
    order: VecDeque<u64>,
}

impl ThumbCache {
    pub fn new(cx: &mut App) -> Entity<Self> {
        let e = cx.new(|_| ThumbCache {
            items: HashMap::new(),
            order: VecDeque::new(),
        });
        cx.observe_release(&e, |cache, cx| {
            for (_, mut item) in cache.items.drain() {
                if let Some(Ok(image)) = item.get() {
                    cx.drop_image(image, None);
                }
            }
        })
        .detach();
        e
    }

    fn touch(&mut self, key: u64) {
        if let Some(i) = self.order.iter().position(|k| *k == key) {
            self.order.remove(i);
        }
        self.order.push_back(key);
    }

    fn evict(&mut self, window: &mut Window, cx: &mut App) {
        while self.order.len() > CAP {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            if let Some(mut item) = self.items.remove(&old)
                && let Some(Ok(image)) = item.get()
            {
                cx.drop_image(image, Some(window));
            }
        }
    }
}

impl ImageCache for ThumbCache {
    fn load(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        let key = hash(resource);
        self.touch(key);
        if let Some(item) = self.items.get_mut(&key) {
            return item.get();
        }
        let fut = AssetLogger::<ImageAssetLoader>::load(resource.clone(), cx);
        let task = cx.background_executor().spawn(fut).shared();
        self.items
            .insert(key, ImageCacheItem::Loading(task.clone()));
        self.evict(window, cx);
        let view = window.current_view();
        window
            .spawn(cx, async move |cx| {
                _ = task.await;
                cx.on_next_frame(move |_, cx| cx.notify(view));
            })
            .detach();
        None
    }
}
