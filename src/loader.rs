//! Loads things for a page without keeping it waiting.
//!
//! Threads only exist while there is work, so a page that is done costs nothing.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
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

/// Something to load.
pub enum Job {
    Document(Url),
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
    Image(Vec<NodeId>, Option<Decoded>),
}

impl Job {
    /// What to deliver if nothing can be done about it.
    fn failed(&self) -> Event {
        match self {
            Self::Document(_) => Event::Document(Err(Error::unexpected())),
            Self::Stylesheet { node, .. } => Event::Stylesheet(*node, None),
            Self::Image { nodes, .. } => Event::Image(nodes.clone(), None),
        }
    }
}

#[derive(Clone)]
pub struct Loader(Arc<Shared>);

struct Shared {
    client: Client,
    queue: Mutex<Queue>,
    deliver: Box<dyn Fn(Event) + Send + Sync>,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    threads: usize,
}

impl Loader {
    /// `deliver` is called from other threads with everything that is done.
    pub fn new(client: Client, deliver: impl Fn(Event) + Send + Sync + 'static) -> Self {
        Self(Arc::new(Shared {
            client,
            queue: Mutex::default(),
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
            Job::Document(url) => {
                Event::Document(self.client.fetch(&url, Kind::Document, None, false))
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
                let image = response.ok().and_then(|response| {
                    decode::decode(&response.body, |size| sizing.fit(Some(size)))
                });
                Event::Image(nodes, image)
            }
        }
    }
}

/// Other files must not be used as a stylesheet, because parts of them could
/// then be found out from how the page looks.
fn is_css(response: &Response) -> bool {
    response.content_type == "text/css"
}
