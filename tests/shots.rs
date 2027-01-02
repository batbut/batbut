//! Makes pictures of pages from a server that runs inside the test, with the Ahem font,
//! where every glyph is a square of 1em.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use batbut::dom::{NodeData, NodeId};
use batbut::fonts::Fonts;
use batbut::loader::{Event, Loader};
use batbut::net::Client;
use batbut::page::Page;
use batbut::shot::{self, MAX_HEIGHT, MAX_WIDTH, Shot, View};
use cosmic_text::fontdb;
use url::Url;

const WHITE: [u8; 3] = [255; 3];
const BLACK: [u8; 3] = [0; 3];
const RED: [u8; 3] = [255, 0, 0];

/// A page that is open, and what was asked for to show it.
struct Tab {
    page: Page,
    events: Receiver<Event>,
    fonts: Fonts,
    paths: Arc<Mutex<Vec<String>>>,
}

impl Tab {
    /// Opens `html`. Next to it is a red image for every path that ends in
    /// `<width>x<height>.png`. Others are not there.
    fn open(html: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/", listener.local_addr().unwrap());
        let paths = Arc::new(Mutex::new(Vec::new()));
        let (log, html) = (paths.clone(), html.to_owned());
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut request = String::new();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                while !request.ends_with("\r\n\r\n") {
                    if reader.read_line(&mut request).unwrap_or(0) == 0 {
                        break;
                    }
                }
                let path = request.split(' ').nth(1).unwrap_or_default();
                let (status, kind, body) = match (path, size(path)) {
                    ("/", _) => ("200 OK", "text/html", html.clone().into_bytes()),
                    (_, Some((width, height))) => ("200 OK", "image/png", image(width, height)),
                    _ => ("404 Not Found", "text/html", Vec::new()),
                };
                if path != "/" {
                    log.lock().unwrap().push(path.to_owned());
                }
                let length = body.len();
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {length}\r\n\
                     Connection: close\r\n\r\n"
                );
                let _ = stream.write_all(&[head.as_bytes(), &body].concat());
            }
        });

        let mut db = fontdb::Database::new();
        db.load_font_data(include_bytes!("fonts/Ahem.ttf").to_vec());
        db.set_serif_family("Ahem");
        let fonts = Fonts::new("en-US".into(), db);
        let (sender, events) = channel();
        let deliver = move |event| drop(sender.send(event));
        let loader = Loader::new(Client::new("test", None), deliver);
        let mut page = Page::open(Url::parse(&address).unwrap(), loader);
        while page.content().is_none() {
            let event = events.recv_timeout(Duration::from_secs(20)).unwrap();
            page.handle(event, &fonts);
        }
        Self {
            page,
            events,
            fonts,
            paths,
        }
    }

    fn shoot(&mut self, view: View) -> Picture {
        let shot = shot::shoot(&mut self.page, &self.events, &mut self.fonts, &view);
        Picture::new(shot.unwrap())
    }

    fn shoot_at(&mut self, view: View, node: NodeId) -> Picture {
        let shot = shot::shoot_at(&mut self.page, &self.events, &mut self.fonts, &view, node);
        Picture::new(shot.unwrap())
    }

    fn top_of(&mut self, node: NodeId, width: u32) -> Option<u32> {
        shot::top_of(&self.page, &mut self.fonts, node, width)
    }

    fn first(&self, name: &str) -> NodeId {
        let dom = self.page.content().unwrap().dom;
        let is_it = |&node: &NodeId| matches!(&dom.node(node).data, NodeData::Element(element) if &*element.name.local == name);
        dom.page_nodes().find(is_it).unwrap()
    }

    /// The images that were asked for, in alphabetical order.
    fn paths(&self) -> Vec<String> {
        let mut paths = self.paths.lock().unwrap().clone();
        paths.sort();
        paths
    }
}

fn size(path: &str) -> Option<(u32, u32)> {
    let (_, size) = path.strip_suffix(".png")?.rsplit_once(['/', '-'])?;
    let (width, height) = size.split_once('x')?;
    Some((width.parse().ok()?, height.parse().ok()?))
}

fn image(width: u32, height: u32) -> Vec<u8> {
    let mut file = Vec::new();
    let mut encoder = png::Encoder::new(&mut file, width, height);
    encoder.set_color(png::ColorType::Rgb);
    let mut writer = encoder.write_header().unwrap();
    let pixels = RED.repeat((width * height) as usize);
    writer.write_image_data(&pixels).unwrap();
    writer.finish().unwrap();
    file
}

/// What another program reads from the PNG.
struct Picture {
    shot: Shot,
    pixels: Vec<[u8; 3]>,
}

impl Picture {
    fn new(shot: Shot) -> Self {
        let decoder = png::Decoder::new(std::io::Cursor::new(&shot.png));
        let mut reader = decoder.read_info().unwrap();
        let mut data = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut data).unwrap();
        assert_eq!((info.width, info.height), (shot.width, shot.height));
        assert_eq!(info.color_type, png::ColorType::Rgb);
        assert_eq!(info.bit_depth, png::BitDepth::Eight);
        let pixels = data.as_chunks().0.to_vec();
        Self { shot, pixels }
    }

    fn at(&self, x: u32, y: u32) -> [u8; 3] {
        self.pixels[(y * self.shot.width + x) as usize]
    }

    fn is_all(&self, color: [u8; 3]) -> bool {
        self.pixels.iter().all(|&pixel| pixel == color)
    }
}

fn view(width: u32, height: u32, scroll: u32) -> View {
    View {
        width,
        height,
        scroll,
        is_full: false,
    }
}

fn full(width: u32) -> View {
    View {
        is_full: true,
        ..view(width, 600, 0)
    }
}

#[test]
fn pictures_show_text_and_images() {
    let html = "<body style='margin:0'><img src=a-20x10.png style='display:block'>\
                <p style='margin:0; line-height:16px; color:#123456'>x";
    let mut tab = Tab::open(html);
    let picture = tab.shoot(view(40, 50, 0));
    assert_eq!((picture.shot.width, picture.shot.height), (40, 50));
    assert_eq!((picture.shot.scroll, picture.shot.page_height), (0, 26));
    assert_eq!(picture.shot.lost_images, 0);
    for (x, y, color) in [
        (0, 0, RED),
        (19, 9, RED),
        (20, 9, WHITE),
        // The edges of the text are not sharp.
        (0, 11, [0x12, 0x34, 0x56]),
        (15, 24, [0x12, 0x34, 0x56]),
        (16, 24, WHITE),
        (0, 26, WHITE),
        (39, 49, WHITE),
    ] {
        assert_eq!(picture.at(x, y), color, "{x}, {y}");
    }

    // Another one of the same page does not need the network again.
    let again = tab.shoot(view(40, 50, 0));
    assert!(again.pixels == picture.pixels);
    assert_eq!(tab.paths(), ["/a-20x10.png"]);
}

#[test]
fn empty_pages_are_white() {
    for html in ["", "<p></p>", "<body style='margin:0'><p style='margin:0'>"] {
        let mut tab = Tab::open(html);
        let picture = tab.shoot(view(30, 20, 0));
        assert!(picture.is_all(WHITE));
        assert_eq!((picture.shot.scroll, picture.shot.lost_images), (0, 0));
        assert!(tab.shoot(full(30)).is_all(WHITE));
    }
    // A picture must have a size.
    let mut tab = Tab::open("<body style='margin:0'>");
    let picture = tab.shoot(view(0, 0, 0));
    assert_eq!((picture.shot.width, picture.shot.height), (1, 1));
    assert_eq!(tab.shoot(full(0)).shot.height, 1);
}

#[test]
fn full_pictures_reach_to_the_end() {
    let html = "<body style='margin:0'><div style='background:red; padding-top:2500px'></div>\
                <div style='background:black; padding-top:30px'></div>";
    let picture = Tab::open(html).shoot(full(10));
    assert_eq!(
        (picture.shot.height, picture.shot.page_height),
        (2530, 2530)
    );
    assert!(picture.pixels[..25_000].iter().all(|&pixel| pixel == RED));
    assert!(picture.pixels[25_000..].iter().all(|&pixel| pixel == BLACK));
}

#[test]
fn full_pictures_are_not_endless() {
    let html = "<body style='margin:0'><div style='background:red; padding-top:900000px'></div>";
    let mut tab = Tab::open(html);
    let picture = tab.shoot(full(7));
    assert_eq!(picture.shot.height, MAX_HEIGHT);
    assert_eq!(picture.shot.page_height, 900_000);
    assert!(picture.is_all(RED));

    let shot = tab.shoot(view(u32::MAX, 3, 0)).shot;
    assert_eq!((shot.width, shot.height), (MAX_WIDTH, 3));
    let shot = tab.shoot(view(2, u32::MAX, 0)).shot;
    assert_eq!((shot.width, shot.height), (2, MAX_HEIGHT));

    // Only as much as needed is laid out.
    let mut tab = Tab::open(&"<p>text".repeat(50_000));
    let shot = tab.shoot(full(200)).shot;
    assert_eq!(shot.height, MAX_HEIGHT);
    assert!(
        (1_000_000..3_000_000).contains(&shot.page_height),
        "{}",
        shot.page_height
    );
}

#[test]
fn scrolling_stops_at_the_end() {
    let html = "<body style='margin:0'><div style='background:red; padding-top:500px'></div>\
                <div style='background:black; padding-top:10px'></div>";
    let mut tab = Tab::open(html);
    let picture = tab.shoot(view(9, 30, 485));
    assert_eq!(picture.shot.scroll, 480);
    for scroll in [480, 510, 99_999, u32::MAX] {
        let end = tab.shoot(view(9, 30, scroll));
        assert_eq!((end.shot.scroll, end.shot.page_height), (480, 510));
        assert_eq!((end.at(0, 19), end.at(0, 20)), (RED, BLACK));
    }
    assert_eq!(tab.shoot(view(9, 30, 100)).shot.scroll, 100);
    // If everything fits, nothing is scrolled.
    assert_eq!(tab.shoot(view(9, 600, 200)).shot.scroll, 0);
}

#[test]
fn broken_images_are_counted() {
    let html = "<body style='margin:0'><img src=gone width=10 height=10><img src=missing alt=x>\
                <img src='http://['><img src=b-8x8.png>\
                <div style='padding-top:5000px'></div><img src=far width=10 height=10>";
    let picture = Tab::open(html).shoot(view(200, 100, 0));
    assert_eq!(picture.shot.lost_images, 3);
    assert!(picture.pixels.contains(&RED));
}

#[test]
fn only_images_in_the_picture_are_loaded() {
    let image = |name: &str| format!("<img src={name}-5x5.png width=5 height=5>");
    let gap = "<div style='padding-top:3000px'></div>";
    let html = [image("a"), image("b"), image("c")].join(gap);
    let mut tab = Tab::open(&html);
    tab.shoot(view(100, 100, 3000));
    assert_eq!(tab.paths(), ["/b-5x5.png"]);
    tab.shoot(full(100));
    assert_eq!(tab.paths(), ["/a-5x5.png", "/b-5x5.png", "/c-5x5.png"]);
}

#[test]
fn images_above_the_picture_count_with_their_size() {
    let html = "<body style='margin:0'><img src=a-10x700.png style='display:block'>\
                <img src=b-10x300.png style='display:block'>\
                <p id=x style='margin:0; line-height:16px'>x</p>\
                <div style='background:red; padding-top:2000px'></div>";
    let mut tab = Tab::open(html);
    let text = tab.first("p");
    // Nothing is known about the images yet.
    assert_eq!(tab.top_of(text, 50), Some(0));
    let picture = tab.shoot_at(view(50, 40, 0), text);
    assert_eq!(picture.shot.scroll, 1000);
    assert_eq!(
        (picture.at(0, 0), picture.at(16, 0), picture.at(0, 16)),
        (BLACK, WHITE, RED)
    );
    assert_eq!(tab.top_of(text, 50), Some(1000));

    // The same place, in a tab that did not load any images either.
    let same = Tab::open(html).shoot(view(50, 40, 1000));
    assert_eq!(same.shot.scroll, 1000);
    assert!(same.pixels == picture.pixels);
}

#[test]
fn pictures_can_start_at_an_element() {
    let html = "<p style='margin-top:3000px'>a</p><u style='display:none'>b</u>\
                <div style='padding-top:3000px'></div>";
    let mut tab = Tab::open(html);
    let (text, hidden) = (tab.first("p"), tab.first("u"));
    let picture = tab.shoot_at(view(50, 50, 77), text);
    assert_eq!((picture.shot.scroll, picture.at(8, 5)), (3000, BLACK));
    assert_eq!(tab.top_of(text, 50), Some(3000));
    assert!(tab.shoot_at(view(50, 50, 0), hidden).shot.scroll > 3000);
    // Everything is still everything.
    let all = tab.shoot_at(full(50), text).shot;
    assert_eq!((all.scroll, all.height), (0, all.page_height));
}

#[test]
fn pictures_show_forms() {
    let picture = |html: &str| Tab::open(html).shoot(view(300, 60, 0)).pixels;
    assert!(picture("<input value=ab>") != picture("<input>"));
    assert!(picture("<input type=password value=ab>") == picture("<input type=password value=xy>"));
    assert!(picture("a<input type=hidden value=ab>b") == picture("ab"));
}
