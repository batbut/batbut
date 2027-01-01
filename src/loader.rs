//! Loads things for a page without keeping it waiting.
//!
//! Threads only exist while there is work, so a page that is done costs nothing.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;

use url::Url;

use crate::decode::{self, Decoded};
use crate::dom::NodeId;
use crate::images::Sizing;
use crate::net::{Client, Error, Kind, Origin, Response};
use crate::text;

/// Enough to hide that most of the time goes into waiting for servers.
const MAX_THREADS: usize = 6;
const STACK_SIZE: usize = 1 << 20;
/// How many pixels of images can wait for the page. It may be busy, and a small
/// file can have millions.
const MAX_WAITING_PIXELS: usize = 16_000_000;

/// Something to load.
pub enum Job {
    Document {
        url: Url,
        /// The one that leads there, if it was not a person.
        page: Option<Origin>,
    },
    Stylesheet {
        node: NodeId,
        url: Url,
        page: Origin,
    },
    Image {
        /// Every place that shows it in this size.
        nodes: Vec<NodeId>,
        url: Url,
        page: Origin,
        sizing: Sizing,
        /// Whether it was shown before, so that it does not have to be checked
        /// for changes.
        again: bool,
    },
}

/// Something that was loaded, or failed to.
pub enum Event {
    Document(Result<Response, Error>),
    Stylesheet(NodeId, Option<String>),
    Image(Vec<NodeId>, Option<Decoded>, Option<Claim>),
}

impl Job {
    /// What to deliver if nothing can be done about it.
    fn failed(&self) -> Event {
        match self {
            Self::Document { .. } => Event::Document(Err(Error::unexpected())),
            Self::Stylesheet { node, .. } => Event::Stylesheet(*node, None),
            Self::Image { nodes, .. } => Event::Image(nodes.clone(), None, None),
        }
    }
}

/// Part of [`MAX_WAITING_PIXELS`], for as long as this exists.
pub struct Claim {
    waiting: Arc<Waiting>,
    pixels: usize,
}

#[derive(Default)]
struct Waiting {
    pixels: Mutex<usize>,
    has_changed: Condvar,
}

impl Claim {
    /// Waits until there is room for `pixels`.
    fn new(waiting: Arc<Waiting>, pixels: usize) -> Self {
        let is_full = |waiting: &mut usize| *waiting + pixels > MAX_WAITING_PIXELS;
        let mut total = waiting
            .has_changed
            .wait_while(waiting.pixels(), is_full)
            .unwrap_or_else(PoisonError::into_inner);
        *total += pixels;
        drop(total);
        Self { waiting, pixels }
    }

    /// Changes it to what is really needed.
    fn resize(&mut self, pixels: usize) {
        let mut total = self.waiting.pixels();
        *total = *total - self.pixels + pixels;
        drop(total);
        self.pixels = pixels;
        self.waiting.has_changed.notify_all();
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.resize(0);
    }
}

impl Waiting {
    fn pixels(&self) -> MutexGuard<'_, usize> {
        self.pixels.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Clone)]
pub struct Loader(Arc<Shared>);

struct Shared {
    client: Arc<Client>,
    queue: Mutex<Queue>,
    waiting: Arc<Waiting>,
    deliver: Box<dyn Fn(Event) + Send + Sync>,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    threads: usize,
}

impl Loader {
    /// `deliver` is called from other threads with everything that is done.
    pub fn new(
        client: impl Into<Arc<Client>>,
        deliver: impl Fn(Event) + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(Shared {
            client: client.into(),
            queue: Mutex::default(),
            waiting: Arc::default(),
            deliver: Box::new(deliver),
        }))
    }

    pub fn load(&self, job: Job) {
        let mut queue = self.0.queue();
        queue.jobs.push_back(job);
        if queue.threads < MAX_THREADS {
            let shared = self.0.clone();
            let thread = thread::Builder::new().stack_size(STACK_SIZE);
            // Without a new thread, one that is already there will get to it.
            if thread.spawn(move || shared.work()).is_ok() {
                queue.threads += 1;
            }
        }
    }

    /// Forgets about images that are not wanted anymore and not being loaded yet.
    /// Returns where they would have been shown.
    pub fn drop_images(&self, is_wanted: impl Fn(&NodeId) -> bool) -> Vec<NodeId> {
        let mut dropped = Vec::new();
        self.0.queue().jobs.retain(|job| match job {
            Job::Image { nodes, .. } if !nodes.iter().any(&is_wanted) => {
                dropped.extend(nodes);
                false
            }
            _ => true,
        });
        dropped
    }

    /// Forgets about stylesheets that are not being loaded yet.
    pub fn drop_stylesheets(&self) {
        let mut queue = self.0.queue();
        queue
            .jobs
            .retain(|job| !matches!(job, Job::Stylesheet { .. }));
    }

    /// Delivers something that did not need loading.
    pub fn deliver(&self, event: Event) {
        (self.0.deliver)(event);
    }
}

impl Shared {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn work(&self) {
        loop {
            let job = {
                let mut queue = self.queue();
                match queue.jobs.pop_front() {
                    Some(job) => job,
                    None => {
                        queue.threads -= 1;
                        return;
                    }
                }
            };
            // Whatever a file does to the code that reads it, the page has to
            // know that it is not going to get it.
            let failed = job.failed();
            let result = catch_unwind(AssertUnwindSafe(|| self.run(job)));
            (self.deliver)(result.unwrap_or(failed));
        }
    }

    fn run(&self, job: Job) -> Event {
        match job {
            Job::Document { url, page } => {
                let response = self
                    .client
                    .fetch(&url, Kind::Document, page.as_ref(), false);
                Event::Document(response)
            }
            Job::Stylesheet { node, url, page } => {
                let response = self
                    .client
                    .fetch(&url, Kind::Stylesheet, Some(&page), false);
                let css = response.ok().filter(is_css);
                Event::Stylesheet(node, css.map(|css| text::decode_css(&css)))
            }
            Job::Image {
                nodes,
                url,
                page,
                sizing,
                again,
            } => {
                let response = self.client.fetch(&url, Kind::Image, Some(&page), again);
                let Ok(response) = response else {
                    return Event::Image(nodes, None, None);
                };
                // How large it is going to be is only known afterwards.
                let most = decode::MAX_BITMAP_PIXELS as usize;
                let mut claim = Claim::new(self.waiting.clone(), most);
                let image = decode::decode(&response.body, |size| sizing.fit(Some(size)));
                claim.resize(image.as_ref().map_or(0, |image| image.bitmap.pixels.len()));
                Event::Image(nodes, image, Some(claim))
            }
        }
    }
}

/// Other files must not be used as a stylesheet, because parts of them could
/// then be found out from how the page looks.
fn is_css(response: &Response) -> bool {
    response.content_type == "text/css"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dom::Dom;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    #[test]
    fn images_wait_until_the_page_has_time_for_them() {
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, 3, 2);
        encoder.set_color(png::ColorType::Grayscale);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[7; 6]).unwrap();
        writer.finish().unwrap();
        let data: String = png.iter().map(|byte| format!("%{byte:02x}")).collect();
        let job = || Job::Image {
            nodes: vec![Dom::DOCUMENT],
            url: Url::parse(&format!("data:image/png,{data}")).unwrap(),
            page: Origin {
                url: Url::parse("http://example.com/").unwrap(),
                is_local: false,
            },
            sizing: Sizing {
                scale: 1.0,
                ..Sizing::default()
            },
            again: false,
        };

        let (sender, events) = channel();
        let loader = Loader::new(Client::new("test", None), move |event| {
            let _ = sender.send(event);
        });
        let waiting = || *loader.0.waiting.pixels();
        let others = Claim::new(loader.0.waiting.clone(), MAX_WAITING_PIXELS);
        for _ in 0..2 {
            loader.load(job());
        }
        assert!(events.recv_timeout(Duration::from_millis(200)).is_err());
        drop(others);
        let next = || events.recv_timeout(Duration::from_secs(20)).unwrap();
        let received = [next(), next()];
        for event in &received {
            assert!(matches!(event, Event::Image(_, Some(_), _)));
        }
        // Each counts for as long as it is not handled.
        assert_eq!(waiting(), 12);
        drop(received);
        assert_eq!(waiting(), 0);
    }

    #[test]
    fn stylesheets_can_be_dropped_before_they_are_loaded() {
        let loader = Loader::new(Client::new("test", None), |_| {});
        let url = Url::parse("data:text/css,").unwrap();
        let page = Origin {
            url: url.clone(),
            is_local: false,
        };
        // As if all threads were busy.
        loader.0.queue().threads = MAX_THREADS;
        loader.load(Job::Document {
            url: url.clone(),
            page: None,
        });
        loader.load(Job::Stylesheet {
            node: Dom::DOCUMENT,
            url,
            page,
        });
        loader.drop_stylesheets();
        assert!(matches!(
            loader.0.queue().jobs.make_contiguous(),
            [Job::Document { .. }]
        ));
    }
}
