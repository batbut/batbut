//! Tabs for programs that use the web without a window, such as an AI in a terminal.
//!
//! Every command is a process of its own. Between two of them nothing runs and no port
//! is open: what a tab shows is on disk until it is closed, and each command loads it
//! from there, does one thing, and ends.
//!
//! What can be used on a page has a number, as in `[e12]`. No two open pages have the
//! same ones, so a number also says which tab is meant, and one from a page that is
//! gone never means something else.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::{Duration, SystemTime};

use url::Url;

use crate::cache::Cache;
use crate::cookies::Cookies;
use crate::dom::NodeId;
use crate::dump::{self, Outcome, Visit, Visitor};
use crate::fonts::Fonts;
use crate::forms::{self, Control, Edit, Sent};
use crate::layout::Layout;
use crate::loader::{Event, Loader};
use crate::net::{Ask, Client, Reach};
use crate::page::{Form, Left, Page};
use crate::proxy::Proxies;
use crate::read::{Marks, Reading};
use crate::shot::{self, View};
use crate::text;

/// Programs can forget to close their tabs. If there are more, the one that was not used
/// for the longest time goes.
const MAX_TABS: usize = 16;
/// Tabs that were not used for this long are closed.
const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// How long it can take between making the folder of a tab and its lock.
const MAX_START: Duration = Duration::from_secs(60);
/// For the files of one tab on disk, in bytes.
const MAX_FILES: u64 = 32 << 20;
/// For the description of a tab on disk, in bytes.
const MAX_STATE: u64 = 64 << 20;
const MAX_HISTORY: usize = 20;
/// In characters, in the list of tabs.
const MAX_TITLE: usize = 80;
/// For what is typed on one page, in bytes, and how many controls can be changed.
const MAX_TYPED: usize = 1 << 20;
const MAX_EDITS: usize = 1000;
/// How much of a page is printed at a time, in bytes. The tools of an AI cut what is
/// longer than about 8000, and then nobody knows where to go on.
const MAX_SHOWN: usize = 6000;
/// This much more is still printed if it is the end.
const MAX_REST: usize = 500;

/// The size of the window that pictures show, in pixels.
const WIDTH: u32 = 1280;
const HEIGHT: u32 = 800;
/// How far to scroll at a time. The rest stays in view.
const STEP: u32 = 700;
/// What stays in view above the place that was scrolled to.
const ABOVE: u32 = 80;

const SIGNATURE: &str = "batbut tab 1";
const PNG: &[u8] = b"\x89PNG\r\n\x1A\n";

/// What a person allows, which has to be the same for all commands on a tab. Otherwise
/// somebody who may only read the web could use what was opened with `--local`, or a
/// website could see that two visitors with different addresses are the same one.
pub struct Allowed {
    pub reach: Reach,
    pub proxies: Proxies,
    /// Whether forms can be sent that change something, for this command only.
    pub sends: bool,
}

#[derive(Debug, PartialEq)]
pub enum Command {
    /// In a new tab, unless there is a number.
    Open {
        url: Url,
        tab: Option<u32>,
    },
    Read {
        tab: Option<u32>,
        part: Part,
        /// Whether to list where the links lead.
        links: bool,
    },
    Click {
        mark: usize,
        tab: Option<u32>,
    },
    Type {
        mark: usize,
        text: String,
        /// Whether to press Enter at the end.
        enter: bool,
        tab: Option<u32>,
    },
    Select {
        mark: usize,
        option: String,
        tab: Option<u32>,
    },
    Scroll {
        to: Scroll,
        tab: Option<u32>,
    },
    Shot {
        file: Option<PathBuf>,
        is_full: bool,
        tab: Option<u32>,
    },
    Back(Option<u32>),
    Forward(Option<u32>),
    Reload(Option<u32>),
    List,
    Close(Option<u32>),
    CloseAll,
}

/// Which part of a page to print.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Part {
    /// From what the address points to, or else the main part.
    Start,
    From(usize),
    All,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Scroll {
    Up,
    Down,
    Top,
    Bottom,
    To(usize),
}

/// The tabs of this user.
pub struct Tabs {
    folder: PathBuf,
    user_agent: String,
    allowed: Allowed,
    /// Number of columns to wrap text at.
    width: Option<usize>,
}

/// A tab that no other process can use until this is dropped.
struct Tab {
    number: u32,
    folder: PathBuf,
    state: State,
    cookies: Arc<Cookies>,
    lock: File,
}

/// What is known about a tab apart from its files.
#[derive(Clone, Debug, Default, PartialEq)]
struct State {
    local: bool,
    sites: Vec<String>,
    proxy: String,
    /// Which one of `places` is shown.
    current: usize,
    places: Vec<Place>,
}

/// A page in the history of a tab.
#[derive(Clone, Debug, PartialEq)]
struct Place {
    url: Url,
    title: String,
    /// See [`Page::is_answer`] and [`Page::is_local`].
    is_answer: bool,
    is_local: bool,
    /// The number of the first control, and how many there are.
    first: usize,
    count: usize,
    fingerprint: u64,
    /// In pixels.
    scroll: u32,
    edits: Vec<(usize, Edit)>,
}

/// A page that is there again as it was left.
struct Resumed {
    page: Page,
    events: Receiver<Event>,
    fonts: Fonts,
    marks: Marks,
}

type Result<T> = std::result::Result<T, String>;

impl Tabs {
    /// `folder` is created if needed.
    pub fn new(
        folder: PathBuf,
        user_agent: String,
        allowed: Allowed,
        width: Option<usize>,
    ) -> Result<Self> {
        create_folder(&folder).map_err(|error| format!("there is no place for tabs: {error}"))?;
        Ok(Self {
            folder,
            user_agent,
            allowed,
            width,
        })
    }

    /// Prints what a page or the list has to `output`, and everything else to
    /// `messages`.
    pub fn run(
        &self,
        command: Command,
        output: &mut impl Write,
        messages: &mut impl Write,
    ) -> Outcome {
        self.close_old();
        let mut talk = Talk {
            output,
            say: &mut |message| dump::say(messages, message),
        };
        let done = match command {
            Command::Open { url, tab } => self.open(url, tab, &mut talk),
            Command::Read { tab, part, links } => self.read(tab, part, links, &mut talk),
            Command::Click { mark, tab } => self.click(mark, tab, &mut talk),
            Command::Type {
                mark,
                text,
                enter,
                tab,
            } => self.type_text(mark, text, enter, tab, &mut talk),
            Command::Select { mark, option, tab } => self.select(mark, &option, tab, &mut talk),
            Command::Scroll { to, tab } => self.scroll(to, tab, &mut talk),
            Command::Shot { file, is_full, tab } => self.shoot(file, is_full, tab, &mut talk),
            Command::Back(tab) => self.travel(tab, false, &mut talk),
            Command::Forward(tab) => self.travel(tab, true, &mut talk),
            Command::Reload(tab) => self.reload(tab, &mut talk),
            Command::List => self.list(&mut talk),
            Command::Close(tab) => self.close(tab, &mut talk),
            Command::CloseAll => self.close_all(&mut talk),
        };
        done.unwrap_or_else(|problem| {
            (talk.say)(&problem);
            Outcome::Failed
        })
    }

    fn open(&self, url: Url, tab: Option<u32>, talk: &mut Talk) -> Result<Outcome> {
        let (mut tab, is_new) = match tab {
            Some(_) => (self.find(tab)?, false),
            None => (self.create(talk)?, true),
        };
        let opened = self.go(&mut tab, talk, |loader| Page::open_for_reading(url, loader));
        // If it worked, it may already be somebody else's.
        if is_new && opened.is_err() && !tab.folder.join("state").exists() {
            self.discard(tab.number, Ok(tab.lock))?;
        }
        opened
    }

    /// Opens another page in `tab` and prints it. The tab stays where it is if there is
    /// none.
    fn go(
        &self,
        tab: &mut Tab,
        talk: &mut Talk,
        open: impl FnOnce(Loader) -> Page,
    ) -> Result<Outcome> {
        let visitor = Visitor::new(self.client(tab)?, Fonts::none());
        let visit = visitor.visit(open);
        self.arrive(tab, visit, false, talk)
    }

    /// Goes on with a page that was loaded, in place of the one before if it is a newer
    /// one of the same.
    fn arrive(
        &self,
        tab: &mut Tab,
        visit: Visit,
        is_newer: bool,
        talk: &mut Talk,
    ) -> Result<Outcome> {
        // Also if it failed, because those were sent already.
        write_private(&tab.folder.join("cookies"), &tab.cookies.write()).map_err(unsaved)?;
        let page = &visit.page;
        if let Some(failure) = page.failure() {
            return Err(format!("{}: {failure}", dump::short(page.url())));
        }

        let controls = page.controls().len();
        let place = Place {
            url: page.url().clone(),
            title: page.title(),
            is_answer: page.is_answer(),
            is_local: page.is_local(),
            first: self.take_numbers(tab, controls)?,
            count: controls,
            fingerprint: page.fingerprint(),
            scroll: 0,
            edits: Vec::new(),
        };
        if is_newer {
            *tab.state.place_mut() = place;
        } else {
            tab.state.push(place);
        }
        tab.save()?;
        if visit.page.is_answer() && !visit.page.is_kept() {
            (talk.say)("the form was sent, but its answer cannot be kept, so this is all of it");
            return self.show(tab, &visit, Part::All, false, talk);
        }
        self.show(tab, &visit, Part::Start, false, talk)
    }

    fn read(&self, tab: Option<u32>, part: Part, links: bool, talk: &mut Talk) -> Result<Outcome> {
        let mut tab = self.find(tab)?;
        self.show_again(&mut tab, part, links, talk)
    }

    /// Prints the page that `tab` has, without asking for it again.
    fn show_again(
        &self,
        tab: &mut Tab,
        part: Part,
        links: bool,
        talk: &mut Talk,
    ) -> Result<Outcome> {
        let visitor = Visitor::new(self.client(tab)?.resuming(), Fonts::none());
        let (page, _) = visitor.open(|loader| tab.state.place().resume(loader));
        if let Some(failure) = page.failure() {
            return Err(format!("{}: {failure}", dump::short(page.url())));
        }
        let (count, fingerprint) = (page.controls().len(), page.fingerprint());
        if !tab.state.place().is_shown_by(&page, count) {
            (talk.say)("the page is not the same as before, so there are new numbers");
            let first = self.take_numbers(tab, count)?;
            let place = tab.state.place_mut();
            (place.first, place.count, place.fingerprint) = (first, count, fingerprint);
            place.is_local = page.is_local();
            place.edits.clear();
        }
        // Also marks it as used.
        tab.save()?;
        let visit = Visit {
            page,
            problem: None,
        };
        self.show(tab, &visit, part, links, talk)
    }

    fn click(&self, mark: usize, tab: Option<u32>, talk: &mut Talk) -> Result<Outcome> {
        let (mut tab, index, page) = self.find_visible(mark, tab)?;
        let node = page.controls()[index];
        match page.control(node).ok_or("this cannot be clicked")? {
            Control::Link => {
                let url = page.link(node)?;
                if url.fragment().is_some() && is_same_document(&url, page.url()) {
                    let place = tab.state.place().clone();
                    tab.state.push(Place { url, ..place });
                    return self.show_again(&mut tab, Part::Start, false, talk);
                }
                self.go(&mut tab, talk, |loader| page.follow(url, Ask::Get, loader))
            }
            Control::Submit => self.send(&mut tab, &page, index, talk),
            Control::Checkbox => {
                let edit = Edit::Check(!page.is_on(node));
                self.edit(&mut tab, page, index, edit, talk)
            }
            Control::Radio => self.edit(&mut tab, page, index, Edit::Check(true), talk),
            Control::Reset => {
                let form: HashSet<NodeId> = page.form_controls(node).into_iter().collect();
                let controls = page.controls();
                let place = tab.state.place_mut();
                let is_in_form = |i| controls.get(i).is_some_and(|node| form.contains(node));
                place.edits.retain(|(i, _)| !is_in_form(*i));
                tab.save()?;
                (talk.say)("everything that was filled in in this form is gone");
                Ok(Outcome::Readable)
            }
            Control::Button => Err(format!(
                "e{mark} needs JavaScript, which batbut does not run"
            )),
            Control::Text | Control::TextArea => Err(format!(
                "e{mark} is a field; to fill it in: batbut type e{mark} \"text\""
            )),
            Control::Select => Err(format!(
                "e{mark} is a list; to choose from it: batbut select e{mark} \"option\""
            )),
            Control::Password => Err("batbut does not type passwords".into()),
            Control::File => Err("batbut does not send files".into()),
        }
    }

    fn type_text(
        &self,
        mark: usize,
        text: String,
        enter: bool,
        tab: Option<u32>,
        talk: &mut Talk,
    ) -> Result<Outcome> {
        let (mut tab, index, mut page) = self.find_visible(mark, tab)?;
        let edit = Edit::Text(text);
        if !enter {
            return self.edit(&mut tab, page, index, edit, talk);
        }
        page.edit(page.controls()[index], &edit)?;
        tab.state.place_mut().change(index, edit)?;
        tab.save()?;
        self.send(&mut tab, &page, index, talk)
    }

    fn select(
        &self,
        mark: usize,
        option: &str,
        tab: Option<u32>,
        talk: &mut Talk,
    ) -> Result<Outcome> {
        let (mut tab, index, page) = self.find_visible(mark, tab)?;
        let node = page.controls()[index];
        if page.control(node) != Some(Control::Select) {
            return Err(format!("e{mark} is not a list to choose from"));
        }
        let option = page.option(node, option)?;
        let edit = match page.is_one_of_many(node, option) {
            true => Edit::Drop(option),
            false => Edit::Choose(option),
        };
        self.edit(&mut tab, page, index, edit, talk)
    }

    /// Changes a control, and remembers that.
    fn edit(
        &self,
        tab: &mut Tab,
        mut page: Page,
        index: usize,
        edit: Edit,
        talk: &mut Talk,
    ) -> Result<Outcome> {
        let node = page.controls()[index];
        page.edit(node, &edit)?;
        let mark = tab.state.place().first + index;
        // Nothing from the page is in here that cannot be seen on it.
        let what = match &edit {
            Edit::Text(text) => format!("has {} characters now", text.chars().count()),
            Edit::Check(true) => "is on now".into(),
            Edit::Check(false) => "is off now".into(),
            Edit::Choose(option) => format!("is \"{}\" now", page.option_name(node, *option)),
            Edit::Drop(option) => {
                format!("is not \"{}\" anymore", page.option_name(node, *option))
            }
        };
        tab.state.place_mut().change(index, edit)?;
        tab.save()?;
        (talk.say)(&format!("e{mark} {what}"));
        Ok(Outcome::Readable)
    }

    /// Sends the form that the control belongs to.
    fn send(&self, tab: &mut Tab, page: &Page, index: usize, talk: &mut Talk) -> Result<Outcome> {
        let Sent { url, submission } = page.submit(page.controls()[index])?;
        if page.url().scheme() == "https" && url.scheme() != "https" {
            return Err(format!(
                "this form would be sent to {} without encryption",
                dump::short(&url)
            ));
        }
        let ask = match submission {
            Some(_) if !self.allowed.sends => {
                return Err(format!(
                    "this form sends something to {}, which can have consequences. A person can \
                     allow that with --send before the command",
                    dump::short(&url)
                ));
            }
            Some(submission) => Ask::Post(Arc::new(submission)),
            None => Ask::Get,
        };
        let is_sent = matches!(ask, Ask::Post(_));
        let answer = self.go(tab, talk, |loader| page.follow(url, ask, loader));
        answer.map_err(|error| match is_sent && error.starts_with(UNSAVED) {
            true => format!("the form was sent, so do not send it again, but {error}"),
            false => error,
        })
    }

    fn scroll(&self, to: Scroll, tab: Option<u32>, talk: &mut Talk) -> Result<Outcome> {
        let (mut tab, index) = match to {
            Scroll::To(mark) => {
                let (tab, index) = self.find_mark(mark, tab)?;
                (tab, Some(index))
            }
            _ => (self.find(tab)?, None),
        };
        let Resumed {
            mut page,
            events,
            mut fonts,
            ..
        } = self.resume(&tab, installed_fonts()?)?;
        let old = tab.state.place().scroll;
        let wanted = match to {
            Scroll::Up => old.saturating_sub(STEP),
            Scroll::Down => old.saturating_add(STEP),
            Scroll::Top => 0,
            Scroll::Bottom => u32::MAX,
            Scroll::To(mark) => {
                let node = page.controls()[index.expect("it was looked up")];
                let view = View {
                    width: WIDTH,
                    height: HEIGHT,
                    scroll: 0,
                    is_full: false,
                };
                // The images above it have to be there, or it moves when they come.
                let shot = shot::shoot_at(&mut page, &events, &mut fonts, &view, node);
                let shot = shot.map_err(|_| format!("e{mark} cannot be seen on the page"))?;
                shot.scroll.saturating_sub(ABOVE)
            }
        };
        let content = page.content().expect("the page is loaded");
        let mut layout = Layout::new(content, WIDTH, 1.0);
        layout.extend_to(content, &mut fonts, wanted as f32 + HEIGHT as f32);
        let end = (layout.height.ceil() as u32).saturating_sub(HEIGHT);
        let scroll = wanted.min(end);
        tab.state.place_mut().scroll = scroll;
        tab.save()?;
        let is_end = layout.is_complete() && scroll == end;
        (talk.say)(&format!(
            "tab {} is {scroll} pixels down{}; to look at it: batbut shot",
            tab.number,
            if is_end { ", at the end" } else { "" }
        ));
        Ok(Outcome::Readable)
    }

    fn shoot(
        &self,
        file: Option<PathBuf>,
        is_full: bool,
        tab: Option<u32>,
        talk: &mut Talk,
    ) -> Result<Outcome> {
        if let Some(file) = &file {
            check_picture(file)?;
        }
        let mut tab = self.find(tab)?;
        let Resumed {
            mut page,
            events,
            mut fonts,
            ..
        } = self.resume(&tab, installed_fonts()?)?;
        let view = View {
            width: WIDTH,
            height: HEIGHT,
            scroll: tab.state.place().scroll,
            is_full,
        };
        let shot = shot::shoot(&mut page, &events, &mut fonts, &view)?;
        if !is_full {
            tab.state.place_mut().scroll = shot.scroll;
        }
        tab.save()?;
        let file = file.unwrap_or_else(|| tab.folder.join("shot.png"));
        write_picture(&file, &shot.png)
            .map_err(|error| format!("the picture cannot be written: {error}"))?;

        let address = dump::short(page.url());
        (talk.say)(&format!("tab {}: {address}", tab.number));
        (talk.say)(&format!(
            "{} by {} pixels, from {} of {}",
            shot.width, shot.height, shot.scroll, shot.page_height
        ));
        if shot.lost_images > 0 {
            (talk.say)(&match shot.lost_images {
                1 => "1 image is missing".into(),
                count => format!("{count} images are missing"),
            });
        }
        let file = std::path::absolute(&file).unwrap_or(file);
        let printed = format!("{}\n", file.display());
        Ok(talk.write(&printed).unwrap_or(Outcome::Readable))
    }

    fn travel(&self, tab: Option<u32>, is_forward: bool, talk: &mut Talk) -> Result<Outcome> {
        let mut tab = self.find(tab)?;
        let State {
            current, places, ..
        } = &mut tab.state;
        let old = *current;
        *current = match is_forward {
            true if *current + 1 < places.len() => *current + 1,
            false if *current > 0 => *current - 1,
            true => return Err("there is no page to go forward to".into()),
            false => return Err("there is no page to go back to".into()),
        };
        // Another place on the same page, where the same is filled in.
        let same = |place: &Place| (place.first, place.count, place.fingerprint);
        if same(&places[old]) == same(&places[*current]) {
            places[*current].edits = places[old].edits.clone();
        }
        self.show_again(&mut tab, Part::Start, false, talk)
    }

    fn reload(&self, tab: Option<u32>, talk: &mut Talk) -> Result<Outcome> {
        let mut tab = self.find(tab)?;
        let place = tab.state.place();
        if place.is_answer {
            return Err("this page is the answer to a form; go back and send it again".into());
        }
        let mut place = place.clone();
        place.edits.clear();
        let visitor = Visitor::new(self.client(&tab)?.reloading(), Fonts::none());
        let visit = visitor.visit(|loader| place.resume(loader));
        self.arrive(&mut tab, visit, true, talk)
    }

    fn list(&self, talk: &mut Talk) -> Result<Outcome> {
        let last = self.last_used();
        let mut printed = String::new();
        for number in self.numbers() {
            let Some(state) = self.peek(number) else {
                continue;
            };
            let sign = if last == Some(number) { "*" } else { " " };
            // The address of something nearby is not for those who cannot go there.
            let what = match self.check(number, &state) {
                Ok(()) => {
                    let place = state.place();
                    let title = forms::quotable(&place.title, MAX_TITLE);
                    format!("{} {title}", dump::short(&place.url))
                }
                Err(_) => "(opened with other flags)".into(),
            };
            let _ = writeln!(printed, "{sign} {number}  {}", text::visible(&what));
        }
        if printed.is_empty() {
            (talk.say)("there are no tabs; to open one: batbut open <address>");
        }
        Ok(talk.write(&printed).unwrap_or(Outcome::Readable))
    }

    fn close(&self, tab: Option<u32>, talk: &mut Talk) -> Result<Outcome> {
        let number = tab.or_else(|| self.last_used());
        let number = number.ok_or("there are no tabs")?;
        if !self.path(number).is_dir() || self.is_starting(number) {
            return Err(format!(
                "there is no tab {number}; to see them: batbut tabs"
            ));
        }
        self.discard(number, self.wait(number))?;
        (talk.say)(&format!("tab {number} is closed"));
        Ok(Outcome::Readable)
    }

    /// Removes a tab, which nobody else can use while this has its lock. Returns whether
    /// anything was open in it.
    fn discard(&self, number: u32, lock: io::Result<File>) -> Result<bool> {
        let folder = self.path(number);
        // Others who wait for it see that it is gone.
        let was_open = fs::remove_file(folder.join("state")).is_ok();
        // Windows does not remove files that are open.
        drop(lock);
        match fs::remove_dir_all(folder) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                Err(format!("tab {number} cannot be closed: {error}"))
            }
            _ => Ok(was_open),
        }
    }

    fn close_all(&self, talk: &mut Talk) -> Result<Outcome> {
        let mut count = 0;
        for number in self.numbers() {
            if !self.is_starting(number) {
                count += u32::from(self.discard(number, self.wait(number))?);
            }
        }
        (talk.say)(&match count {
            1 => "closed 1 tab".into(),
            _ => format!("closed {count} tabs"),
        });
        Ok(Outcome::Readable)
    }

    /// Prints part of a page.
    fn show(
        &self,
        tab: &Tab,
        visit: &Visit,
        part: Part,
        links: bool,
        talk: &mut Talk,
    ) -> Result<Outcome> {
        // Everything is saved, and whoever reads this can take long.
        let _ = tab.lock.unlock();
        let Visit { page, problem } = visit;
        let (number, place) = (tab.number, tab.state.place());
        let mut is_first = true;
        let mut say = |message: &str| match std::mem::take(&mut is_first) {
            true => (talk.say)(&format!("tab {number}: {message}")),
            false => (talk.say)(message),
        };
        if page.form() == Form::Image {
            say(&dump::short(page.url()));
            say("this is an image; to look at it: batbut shot");
            return Ok(Outcome::Readable);
        }
        let marks = Marks::new(&page.controls(), place.first);
        let (reading, outcome) = dump::read(page, problem.as_ref(), Some(&marks), &mut say);
        let Some(reading) = reading else {
            return Ok(outcome);
        };
        let fragment = place.url.fragment().unwrap_or_default();
        let is_lost = reading.target.is_none() && !matches!(fragment, "" | "top");
        if is_lost && part == Part::Start {
            say("the page does not have the place that the address points to");
        }

        let shown = excerpt(&reading, part);
        let length = reading.text.len();
        if shown.end < length {
            say(&format!(
                "these are {} to {} of {length} bytes; to go on: batbut read --tab {number} \
                 --from {}",
                shown.start, shown.end, shown.end
            ));
        } else if shown.start > 0 {
            say(&format!(
                "these are {} to {length}, the last bytes",
                shown.start
            ));
        }
        if shown.start > 0 && part == Part::Start {
            say("what comes before that: --from 0");
        }

        let text = &reading.text[shown.clone()];
        let mut printed = match self.width.filter(|_| page.form() != Form::Text) {
            Some(width) => {
                let inside = |at: usize| at.clamp(shown.start, shown.end) - shown.start;
                let code = reading.code.iter();
                let code: Vec<_> = code
                    .map(|code| inside(code.start)..inside(code.end))
                    .filter(|code| !code.is_empty())
                    .collect();
                dump::wrap(text, &code, width)
            }
            None => text.to_owned(),
        };
        if !printed.is_empty() {
            printed.push('\n');
        }
        if links {
            printed.push('\n');
            for mark in &reading.marks {
                if shown.contains(&mark.range.start)
                    && let Some(address) = mark.address
                {
                    let address = dump::without_brackets(&reading.addresses[address]);
                    let _ = writeln!(printed, "[e{}] {address}", mark.number);
                }
            }
        }
        Ok(talk.write(&printed).unwrap_or(outcome))
    }

    /// Loads the page of `tab` as it was left, to do something with it.
    fn resume(&self, tab: &Tab, fonts: Fonts) -> Result<Resumed> {
        let visitor = Visitor::new(self.client(tab)?.resuming(), fonts);
        let place = tab.state.place();
        let (page, events) = visitor.open(|loader| place.resume(loader));
        if let Some(failure) = page.failure() {
            return Err(format!("{}: {failure}", dump::short(page.url())));
        }
        let controls = page.controls();
        if !place.is_shown_by(&page, controls.len()) {
            // What takes too long to read ends somewhere else each time.
            if page.is_cut() && place.fingerprint == page.fingerprint() {
                return Err("the page is too complicated, so it can only be read".into());
            }
            return Err(format!(
                "the page is not the same as before, so read it again: batbut read --tab {}",
                tab.number
            ));
        }
        Ok(Resumed {
            marks: Marks::new(&controls, place.first),
            page,
            events,
            fonts: visitor.into_fonts(),
        })
    }

    fn client(&self, tab: &Tab) -> Result<Client> {
        let cache = Cache::open(tab.folder.join("files"), MAX_FILES).map_err(unsaved)?;
        let Allowed { reach, proxies, .. } = &self.allowed;
        Client::for_tab(&self.user_agent, cache, reach.clone())
            .with_cookies(tab.cookies.clone())
            .with_proxies(proxies)
    }

    /// The tab with this number, or the last one that was used.
    fn find(&self, number: Option<u32>) -> Result<Tab> {
        let number = number.or_else(|| self.last_used());
        let number = number.ok_or("there are no tabs; to open one: batbut open <address>")?;
        let tab = self.lock(number)?;
        self.check(number, &tab.state)?;
        Ok(tab)
    }

    /// The tab where `mark` can be seen, and which of its controls that is.
    fn find_mark(&self, mark: usize, number: Option<u32>) -> Result<(Tab, usize)> {
        let has_mark = |place: &Place| (place.first..place.first + place.count).contains(&mark);
        let mut left = None;
        for number in number.map_or_else(|| self.numbers(), |number| vec![number]) {
            let Some(state) = self.peek(number) else {
                continue;
            };
            if has_mark(state.place()) {
                let tab = self.find(Some(number))?;
                let place = tab.state.place();
                // Somebody else can have used the tab in between.
                let index = mark.checked_sub(place.first).filter(|_| has_mark(place));
                let index = index.ok_or("the tab shows another page now")?;
                return Ok((tab, index));
            } else if state.places.iter().any(has_mark) {
                left = Some(number);
            }
        }
        Err(match left {
            Some(number) => format!(
                "e{mark} is from a page that tab {number} does not show anymore; to see what it \
                 shows: batbut read --tab {number}"
            ),
            None => format!("there is no e{mark}; to see what there is: batbut read"),
        })
    }

    /// Like [`Self::find_mark`], and loads the page. What nobody can see must not be used
    /// only because a page says so.
    fn find_visible(&self, mark: usize, number: Option<u32>) -> Result<(Tab, usize, Page)> {
        let (tab, index) = self.find_mark(mark, number)?;
        let Resumed { page, marks, .. } = self.resume(&tab, Fonts::none())?;
        let reading = page.read(Some(&marks)).expect("the page is loaded");
        match reading.marks.iter().any(|other| other.number == mark) {
            true => Ok((tab, index, page)),
            false => Err(format!("e{mark} cannot be seen on the page")),
        }
    }

    /// Whether this command can use a tab; see [`Allowed`].
    fn check(&self, number: u32, state: &State) -> Result<()> {
        let now = State::new(&self.allowed);
        let flags = |state: &State| {
            let mut flags = Vec::new();
            flags.extend(state.local.then(|| "--local".to_owned()));
            flags.extend(state.sites.iter().map(|site| format!("--site {site}")));
            if !state.proxy.is_empty() {
                flags.push(format!("the proxy {}", state.proxy));
            }
            match flags.is_empty() {
                true => "neither flags nor a proxy".to_owned(),
                false => flags.join(" and "),
            }
        };
        let is_same =
            (now.local, &now.sites, &now.proxy) == (state.local, &state.sites, &state.proxy);
        match is_same {
            true => Ok(()),
            false => Err(format!(
                "tab {number} was opened with {}, and this command has {}; they have to be the \
                 same, before the command, or open the address in a new tab",
                flags(state),
                flags(&now)
            )),
        }
    }

    fn path(&self, number: u32) -> PathBuf {
        self.folder.join(number.to_string())
    }

    /// The numbers of all tabs, in order.
    fn numbers(&self) -> Vec<u32> {
        let folders = fs::read_dir(&self.folder).into_iter().flatten().flatten();
        let mut numbers: Vec<u32> = folders
            .filter_map(|folder| folder.file_name().to_str()?.parse().ok())
            .collect();
        numbers.sort_unstable();
        numbers
    }

    /// When a tab was used. One that is just being opened has no state yet.
    fn used(&self, number: u32) -> Option<SystemTime> {
        let folder = self.path(number);
        let state = fs::metadata(folder.join("state"));
        state
            .or_else(|_| fs::metadata(folder))
            .ok()?
            .modified()
            .ok()
    }

    fn last_used(&self) -> Option<u32> {
        let opened = self.numbers().into_iter();
        let opened = opened.filter(|&number| self.path(number).join("state").exists());
        opened.max_by_key(|&number| (self.used(number), number))
    }

    /// What a tab shows, without waiting for others that use it.
    fn peek(&self, number: u32) -> Option<State> {
        State::load(&self.path(number)).ok()
    }

    /// Waits until nobody else uses a tab. Even a damaged one can be closed then.
    fn wait(&self, number: u32) -> io::Result<File> {
        // Not made here, because that would bring back what was just closed.
        let mut options = File::options();
        let options = options.read(true).write(true);
        let lock = options.open(self.path(number).join("lock"))?;
        lock.lock()?;
        Ok(lock)
    }

    fn lock(&self, number: u32) -> Result<Tab> {
        let folder = self.path(number);
        let missing = format!("there is no tab {number}; to see them: batbut tabs");
        let lock = self.wait(number).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => missing.clone(),
            _ => unsaved(error),
        })?;
        // It can have been closed in the meantime.
        let state = State::load(&folder).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => missing,
            _ => format!("tab {number} is damaged; to get rid of it: batbut close --tab {number}"),
        })?;
        let cookies = fs::read_to_string(folder.join("cookies")).unwrap_or_default();
        Ok(Tab {
            number,
            folder,
            state,
            cookies: Arc::new(Cookies::read(&cookies)),
            lock,
        })
    }

    /// Makes an empty tab.
    fn create(&self, talk: &mut Talk) -> Result<Tab> {
        let all = self.numbers();
        let (left_over, mut numbers): (Vec<u32>, Vec<u32>) =
            all.iter().partition(|&&number| self.is_unused(number));
        for number in left_over {
            if !self.is_starting(number) {
                self.remove_unused(number);
            }
        }
        // Others can use them in the meantime, so each time is only read once.
        numbers.sort_by_cached_key(|&number| self.used(number));
        let extra = (numbers.len() + 1).saturating_sub(MAX_TABS);
        for &number in &numbers[..extra] {
            if self.remove_unused(number) {
                (talk.say)(&format!("closed tab {number}, because there are too many"));
            }
        }
        let mut number = all.iter().max().map_or(1, |last| last.saturating_add(1));
        let folder = loop {
            let folder = self.path(number);
            match create_new_folder(&folder) {
                Ok(()) => break folder,
                // Somebody else was faster.
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => number += 1,
                Err(error) => return Err(unsaved(error)),
            }
        };
        let lock = File::create(folder.join("lock")).map_err(unsaved)?;
        lock.lock().map_err(unsaved)?;
        Ok(Tab {
            number,
            folder,
            state: State::new(&self.allowed),
            cookies: Arc::default(),
            lock,
        })
    }

    /// Removes a tab unless somebody is using it. Returns whether it is gone.
    fn remove_unused(&self, number: u32) -> bool {
        match File::options()
            .write(true)
            .open(self.path(number).join("lock"))
        {
            Ok(lock) if lock.try_lock().is_err() => false,
            lock => self.discard(number, lock).is_ok(),
        }
    }

    /// Whether nothing is open in a folder, and nobody is opening something there. It
    /// is what is left of a command that was stopped, or a tab right before it is locked.
    fn is_unused(&self, number: u32) -> bool {
        let folder = self.path(number);
        let lock = File::options().write(true).open(folder.join("lock"));
        !folder.join("state").exists() && lock.map_or(true, |lock| lock.try_lock().is_ok())
    }

    /// Whether somebody may be about to lock a new tab. To close it, one is too early.
    fn is_starting(&self, number: u32) -> bool {
        let age = self.used(number).and_then(|used| used.elapsed().ok());
        self.is_unused(number) && age.is_none_or(|age| age <= MAX_START)
    }

    fn close_old(&self) {
        for number in self.numbers() {
            let age = self.used(number).and_then(|used| used.elapsed().ok());
            if age.is_some_and(|age| age > MAX_AGE) {
                self.remove_unused(number);
            }
        }
    }

    /// Returns the first of `count` numbers that no other page has.
    fn take_numbers(&self, tab: &Tab, count: usize) -> Result<usize> {
        let mut options = File::options();
        let options = options.read(true).write(true).create(true).truncate(false);
        let path = self.folder.join("next");
        let file = options.open(&path).map_err(unsaved)?;
        file.lock().map_err(unsaved)?;
        // Small numbers are easier to use, so they start again, but only when nobody can
        // still have one from before.
        let is_only = tab.state.places.is_empty() && self.numbers() == [tab.number];
        let last = file.metadata().and_then(|file| file.modified());
        let is_old = last.is_ok_and(|last| last.elapsed().is_ok_and(|age| age > MAX_AGE));
        let mut first = 1;
        if !(is_only && is_old) {
            let mut text = String::new();
            let _ = (&file).take(32).read_to_string(&mut text);
            first = text.trim().parse().unwrap_or(1);
            // The file can be damaged, but this has to be right.
            for state in self.numbers().into_iter().filter_map(|n| self.peek(n)) {
                let ends = state.places.iter().map(|place| place.first + place.count);
                first = ends.fold(first, usize::max);
            }
        }
        let next = first
            .checked_add(count)
            .ok_or("there are no numbers left")?;
        // It is never empty, so a full disk or a command that is stopped cannot make the
        // numbers start again.
        let text = next.to_string();
        let mut file = &file;
        io::Seek::rewind(&mut file).map_err(unsaved)?;
        file.write_all(text.as_bytes()).map_err(unsaved)?;
        file.set_len(text.len() as u64).map_err(unsaved)?;
        Ok(first)
    }
}

/// Where the words go.
struct Talk<'a> {
    output: &'a mut dyn Write,
    say: &'a mut dyn FnMut(&str),
}

impl Talk<'_> {
    /// Returns an outcome only if that did not work.
    fn write(&mut self, printed: &str) -> Option<Outcome> {
        dump::write(printed, &mut self.output, self.say)
    }
}

impl Tab {
    fn save(&self) -> Result<()> {
        write_private(&self.folder.join("state"), &self.state.write()).map_err(unsaved)
    }
}

impl State {
    fn new(allowed: &Allowed) -> Self {
        let mut sites = allowed.reach.sites.clone();
        sites.sort();
        sites.dedup();
        Self {
            local: allowed.reach.local,
            sites,
            proxy: allowed.proxies.name(),
            ..Self::default()
        }
    }

    fn place(&self) -> &Place {
        &self.places[self.current]
    }

    fn place_mut(&mut self) -> &mut Place {
        &mut self.places[self.current]
    }

    /// Goes to a new page. Those that were ahead are gone then.
    fn push(&mut self, place: Place) {
        self.places.truncate(self.current + 1);
        self.places.push(place);
        if self.places.len() > MAX_HISTORY {
            self.places.remove(0);
        }
        self.current = self.places.len() - 1;
    }

    fn load(folder: &Path) -> io::Result<Self> {
        let mut text = String::new();
        let file = File::open(folder.join("state"))?;
        file.take(MAX_STATE).read_to_string(&mut text)?;
        Self::read(&text).ok_or_else(|| io::ErrorKind::InvalidData.into())
    }

    fn write(&self) -> String {
        let mut text = format!(
            "{SIGNATURE}\nlocal {}\nproxy {}\ncurrent {}\n",
            self.local,
            escape(&self.proxy),
            self.current
        );
        for site in &self.sites {
            let _ = writeln!(text, "site {}", escape(site));
        }
        for place in &self.places {
            let Place {
                url,
                title,
                is_answer,
                is_local,
                first,
                count,
                fingerprint,
                scroll,
                edits,
            } = place;
            let _ = writeln!(
                text,
                "page {first} {count} {fingerprint} {scroll} {is_answer} {is_local} {url}\n\
                 title {}",
                escape(title)
            );
            for (index, edit) in edits {
                let _ = match edit {
                    Edit::Text(typed) => writeln!(text, "text {index} {}", escape(typed)),
                    Edit::Check(is_on) => writeln!(text, "check {index} {is_on}"),
                    Edit::Choose(option) => writeln!(text, "choose {index} {option}"),
                    Edit::Drop(option) => writeln!(text, "drop {index} {option}"),
                };
            }
        }
        text.push_str("end\n");
        text
    }

    /// `None` if it is not exactly what [`Self::write`] gives, or has no page.
    fn read(text: &str) -> Option<Self> {
        let mut lines = text.strip_suffix("end\n")?.lines();
        if lines.next()? != SIGNATURE {
            return None;
        }
        let mut state = Self::default();
        for line in lines {
            let (name, value) = line.split_once(' ')?;
            let place = state.places.last_mut();
            match name {
                "local" => state.local = value.parse().ok()?,
                "proxy" => state.proxy = unescape(value),
                "current" => state.current = value.parse().ok()?,
                "site" => state.sites.push(unescape(value)),
                "page" => {
                    let mut parts = value.splitn(7, ' ');
                    state.places.push(Place {
                        first: parts.next()?.parse().ok()?,
                        count: parts.next()?.parse().ok()?,
                        fingerprint: parts.next()?.parse().ok()?,
                        scroll: parts.next()?.parse().ok()?,
                        is_answer: parts.next()?.parse().ok()?,
                        is_local: parts.next()?.parse().ok()?,
                        url: Url::parse(parts.next()?).ok()?,
                        title: String::new(),
                        edits: Vec::new(),
                    });
                }
                "title" => place?.title = unescape(value),
                "text" | "check" | "choose" | "drop" => {
                    let (index, value) = value.split_once(' ')?;
                    let edit = match name {
                        "text" => Edit::Text(unescape(value)),
                        "check" => Edit::Check(value.parse().ok()?),
                        "drop" => Edit::Drop(value.parse().ok()?),
                        _ => Edit::Choose(value.parse().ok()?),
                    };
                    place?.edits.push((index.parse().ok()?, edit));
                }
                _ => return None,
            }
        }
        let fits = |place: &Place| place.first.checked_add(place.count).is_some();
        let is_whole = state.current < state.places.len() && state.places.iter().all(fits);
        is_whole.then_some(state)
    }
}

impl Place {
    /// Whether `page`, which has `count` controls, is the one that the numbers are for.
    fn is_shown_by(&self, page: &Page, count: usize) -> bool {
        (self.count, self.fingerprint) == (count, page.fingerprint())
    }

    /// Starts to load the page as it was left.
    fn resume(&self, loader: Loader) -> Page {
        let ask = if self.is_answer {
            Ask::Answer(self.fingerprint)
        } else {
            Ask::Get
        };
        let left = Left {
            is_local: self.is_local,
            fingerprint: self.fingerprint,
            edits: self.edits.clone(),
        };
        Page::resume(self.url.clone(), ask, left, loader)
    }

    /// Remembers a change, in the order in which they have to be made again.
    fn change(&mut self, index: usize, edit: Edit) -> Result<()> {
        self.edits.retain(|(other, old)| match (old, &edit) {
            _ if *other != index => true,
            // Some lists can have several.
            (Edit::Choose(old) | Edit::Drop(old), Edit::Choose(new) | Edit::Drop(new)) => {
                old != new
            }
            _ => false,
        });
        self.edits.push((index, edit));
        let typed = self.edits.iter().map(|(_, edit)| match edit {
            Edit::Text(text) => text.len(),
            _ => 0,
        });
        if typed.sum::<usize>() > MAX_TYPED || self.edits.len() > MAX_EDITS {
            return Err("there is too much filled in on this page".into());
        }
        Ok(())
    }
}

/// Which part of the text to print. It starts and ends with a line where possible, and
/// never in the middle of a mark.
fn excerpt(reading: &Reading, part: Part) -> std::ops::Range<usize> {
    let text = &*reading.text;
    let start = match part {
        Part::All => return 0..text.len(),
        Part::From(start) => text.floor_char_boundary(start),
        Part::Start => {
            let start = reading.target.or(reading.main).unwrap_or(0);
            let start = text.floor_char_boundary(start);
            start + text[start..].len() - text[start..].trim_start_matches('\n').len()
        }
    };
    // The first mark that is not over at `at`.
    let mark_after = |at: usize| {
        let after = reading.marks.partition_point(|mark| mark.range.end <= at);
        reading.marks.get(after).map(|mark| &mark.range)
    };
    let within = |at: usize| mark_after(at).map_or(at, |mark| at.min(mark.start));
    let start = within(start);
    if text.len() - start <= MAX_SHOWN + MAX_REST {
        return start..text.len();
    }
    let most = text.floor_char_boundary(start + MAX_SHOWN);
    let part = &text[start..most];
    // A single long line, such as a table row, is cut between words.
    let end = part.rfind('\n').filter(|&end| end > MAX_SHOWN / 2);
    let end = end.or_else(|| part.rfind(' ')).filter(|&end| end > 0);
    let end = within(end.map_or(most, |end| start + end));
    if end > start {
        return start..end;
    }
    // A list with many long options can take more than all of this.
    start..mark_after(start).map_or(most, |mark| mark.end)
}

fn is_same_document(a: &Url, b: &Url) -> bool {
    let without = |url: &Url| {
        let mut url = url.clone();
        url.set_fragment(None);
        url
    };
    without(a) == without(b)
}

fn installed_fonts() -> Result<Fonts> {
    Fonts::installed().ok_or_else(|| "no fonts are installed, so there is nothing to see".into())
}

/// Whether a picture can be put there. What is there already must be a picture too,
/// because programs can be allowed to run this without asking.
fn check_picture(path: &Path) -> Result<()> {
    let extension = path.extension().unwrap_or_default();
    if !extension.eq_ignore_ascii_case("png") {
        return Err("the name of a picture has to end with .png".into());
    }
    let is_picture = match fs::metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(error) => return Err(format!("the picture cannot be written: {error}")),
        // Opening a pipe would already take forever.
        Ok(metadata) if !metadata.is_file() => false,
        Ok(_) => {
            let mut start = Vec::new();
            let file = File::open(path).map(|file| file.take(PNG.len() as u64));
            let read = file.and_then(|mut file| file.read_to_end(&mut start));
            read.is_ok() && start == PNG
        }
    };
    match is_picture {
        true => Ok(()),
        false => Err("there is something else with this name, which batbut leaves alone".into()),
    }
}

/// Takes the place of an older picture only once it is complete.
fn write_picture(path: &Path, png: &[u8]) -> io::Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(format!(".{}.tmp", std::process::id()));
    let temporary = path.with_file_name(name);
    let mut file = File::create_new(&temporary)?;
    let written = file.write_all(png);
    drop(file);
    let moved = written.and_then(|()| fs::rename(&temporary, path));
    if moved.is_err() {
        let _ = fs::remove_file(temporary);
    }
    moved
}

/// Writes a file that only this user can read, so that others never see half of it.
fn write_private(path: &Path, text: &str) -> io::Result<()> {
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut options = File::options();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options
        .open(&temporary)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .and_then(|()| fs::rename(&temporary, path));
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

fn create_folder(path: &Path) -> io::Result<()> {
    private_folder().recursive(true).create(path)
}

fn create_new_folder(path: &Path) -> io::Result<()> {
    private_folder().create(path)
}

/// Nobody else should see what is open.
fn private_folder() -> fs::DirBuilder {
    #[cfg_attr(not(unix), expect(unused_mut))]
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
}

const UNSAVED: &str = "the tab cannot be kept";

fn unsaved(error: io::Error) -> String {
    format!("{UNSAVED}: {error}")
}

/// Puts text in one line.
fn escape(text: &str) -> String {
    let text = text.replace('\\', "\\\\");
    text.replace('\n', "\\n").replace('\r', "\\r")
}

fn unescape(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        plain.push(match c {
            '\\' => match chars.next() {
                Some('n') => '\n',
                Some('r') => '\r',
                Some(other) => other,
                None => break,
            },
            c => c,
        });
    }
    plain
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read::Mark;

    fn place(path: &str) -> Place {
        Place {
            url: Url::parse("https://a.test").unwrap().join(path).unwrap(),
            title: "a.test — A\\B\n".into(),
            is_answer: path.len() > 1,
            is_local: path.len() == 1,
            first: 7,
            count: 3,
            fingerprint: u64::MAX,
            scroll: 700,
            edits: vec![
                (2, Edit::Text("a\\n b\r\nc ".into())),
                (0, Edit::Check(false)),
                (1, Edit::Choose(4)),
                (4, Edit::Text(String::new())),
            ],
        }
    }

    #[test]
    fn tabs_are_the_same_after_writing_them() {
        let state = State {
            local: true,
            sites: vec!["a.test".into(), "127.0.0.1".into()],
            proxy: "socks5h://127.0.0.1:9050".into(),
            current: 1,
            places: vec![place("/"), place("/b?c=d%20e#f")],
        };
        let text = state.write();
        assert_eq!(State::read(&text), Some(state));
        // Whatever is missing, it is not taken for a tab.
        for (end, _) in text.char_indices() {
            assert_eq!(State::read(&text[..end]), None);
        }
        let damaged = [
            text.replace("current 1", "current 2"),
            text.replace("7 3 ", &format!("{} 3 ", usize::MAX)),
            text.replace("local true", "local maybe"),
            text.replace("batbut tab 1", "batbut tab 0"),
            text.replace("title", "other"),
        ];
        for text in damaged {
            assert_eq!(State::read(&text), None, "{text}");
        }
    }

    #[test]
    fn history_has_an_end() {
        let mut state = State::default();
        for i in 0..MAX_HISTORY + 5 {
            state.push(place(&format!("/{i}")));
        }
        assert_eq!(state.places.len(), MAX_HISTORY);
        assert_eq!(state.place().url.path(), "/24");
        state.current = 3;
        state.push(place("/new"));
        assert_eq!((state.places.len(), state.current), (5, 4));
    }

    #[test]
    fn changes_are_remembered_once() {
        let mut place = place("/");
        place.change(2, Edit::Text("x".into())).unwrap();
        assert_eq!(place.edits.len(), 4);
        assert_eq!(place.edits[3], (2, Edit::Text("x".into())));
        for option in [4, 5, 4] {
            place.change(1, Edit::Choose(option)).unwrap();
        }
        let chosen = [(1, Edit::Choose(5)), (1, Edit::Choose(4))];
        assert_eq!(place.edits[3..], chosen);
        let long = "x".repeat(MAX_TYPED);
        assert!(place.change(9, Edit::Text(long)).is_err());
        place.edits.clear();
        for i in 0..MAX_EDITS {
            place.change(i, Edit::Check(true)).unwrap();
        }
        assert!(place.change(MAX_EDITS, Edit::Check(true)).is_err());
    }

    #[test]
    fn parts_of_a_page_have_whole_marks() {
        let mut reading = Reading::default();
        for i in 0..3000 {
            reading.text.push_str(if i % 7 == 0 { "é" } else { "abc " });
            let start = reading.text.len();
            reading.text.push_str(&format!("[e{i}]"));
            let range = start..reading.text.len();
            reading.marks.push(Mark {
                range,
                number: i,
                address: None,
            });
        }
        let length = reading.text.len();
        for from in (0..length + 10).step_by(37) {
            let part = excerpt(&reading, Part::From(from));
            assert!(part.end - part.start <= MAX_SHOWN + MAX_REST + 10);
            assert!(part.end > part.start || from >= length);
            for end in [part.start, part.end] {
                assert!(reading.text.is_char_boundary(end));
                let mut marks = reading.marks.iter();
                assert!(!marks.any(|mark| mark.range.start < end && end < mark.range.end));
            }
        }
        assert_eq!(excerpt(&reading, Part::All), 0..length);
    }

    #[test]
    fn files_are_private() {
        let folder = crate::cache::tests::Folder::new("private");
        let allowed = Allowed {
            reach: Reach {
                local: false,
                sites: Vec::new(),
            },
            proxies: Proxies::default(),
            sends: false,
        };
        let tabs = Tabs::new(folder.0.join("tabs"), "test".into(), allowed, None).unwrap();
        let mut output = Vec::new();
        let mut talk = Talk {
            output: &mut output,
            say: &mut |_| {},
        };
        let mut tab = tabs.create(&mut talk).unwrap();
        tab.state.push(place("/"));
        tab.save().unwrap();
        #[cfg(unix)]
        for (path, mode) in [("tabs", 0o700), ("tabs/1", 0o700), ("tabs/1/state", 0o600)] {
            use std::os::unix::fs::PermissionsExt;
            let permissions = fs::metadata(folder.0.join(path)).unwrap().permissions();
            assert_eq!(permissions.mode() & 0o777, mode, "{path}");
        }
        // Tabs that were forgotten go away by themselves, unless somebody uses them.
        let old = SystemTime::now() - 2 * MAX_AGE;
        let state = folder.0.join("tabs/1/state");
        let file = File::options().write(true).open(state).unwrap();
        file.set_modified(old).unwrap();
        drop(file);
        tabs.close_old();
        assert_eq!(tabs.numbers(), [1]);
        drop(tab);
        tabs.close_old();
        assert!(tabs.numbers().is_empty());
        // So does what is left of commands that were stopped.
        #[cfg(unix)]
        {
            for number in [1, 2] {
                let folder = folder.0.join(format!("tabs/{number}"));
                create_new_folder(&folder).unwrap();
                fs::write(folder.join("lock"), "").unwrap();
            }
            let folder = File::open(folder.0.join("tabs/1")).unwrap();
            folder
                .set_modified(SystemTime::now() - 2 * MAX_START)
                .unwrap();
            let mut talk = Talk {
                output: &mut Vec::new(),
                say: &mut |_| {},
            };
            assert_eq!(tabs.create(&mut talk).unwrap().number, 3);
            assert_eq!(tabs.numbers(), [2, 3]);
        }
    }
}
