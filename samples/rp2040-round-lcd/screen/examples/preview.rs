//! Every screen the round LCD shows, drawn on the host into BMP images, to
//! compare with the panel when the screens are checked by eye: each home
//! screen state (with three peers and the test key), the write's progress,
//! zero to four peers, and the boot extension's five screens. The corners
//! outside the round panel are dark grey. `sheet.bmp` puts them all on one
//! image, in the order `index.txt` lists them.
//!
//!     cargo run --example preview -- <dir>

use std::fmt::Write as _;
use std::path::PathBuf;

use dagon_format::Version;
use embedded_graphics::pixelcolor::raw::RawU16;
use embedded_graphics::pixelcolor::Rgb565;
use embedded_graphics::prelude::*;
use rp2040_round_lcd_screen::frame::Frame;
use rp2040_round_lcd_screen::home::{self, Home, Peer, Status};
use rp2040_round_lcd_screen::{gauge_rgb, screen, text_rgb, Stage, BACKGROUND, GAUGE, SIZE, TEXT};

const N: usize = SIZE as usize;
/// Outside the round panel.
const BEZEL: [u8; 3] = [0x20, 0x20, 0x20];
const COLUMNS: usize = 5;
const GAP: usize = 8;

const PEERS: [Peer; 4] = [
    Peer {
        name: "seg",
        link: "i2c0",
    },
    Peer {
        name: "watch",
        link: "pio-uart",
    },
    Peer {
        name: "third",
        link: "i2c0",
    },
    Peer {
        name: "fourth",
        link: "i2c0",
    },
];

/// RGB, row by row from the top.
type Image = Vec<[u8; 3]>;

fn rgb(c: u16) -> [u8; 3] {
    let c = Rgb565::from(RawU16::new(c));
    [
        c.r() << 3 | c.r() >> 2,
        c.g() << 2 | c.g() >> 4,
        c.b() << 3 | c.b() >> 2,
    ]
}

fn round(px: impl Fn(usize, usize) -> u16) -> Image {
    let r = N as f32 / 2.0;
    let mut img = Vec::with_capacity(N * N);
    for y in 0..N {
        for x in 0..N {
            let (dx, dy) = (x as f32 + 0.5 - r, y as f32 + 0.5 - r);
            img.push(if dx * dx + dy * dy > r * r {
                BEZEL
            } else {
                rgb(px(x, y))
            });
        }
    }
    img
}

fn home_screen(status: Status, percent: Option<u8>, peers: usize, test_key: bool) -> Image {
    let h = Home {
        name: "hub",
        version: Version::new(1, 10, 0),
        status,
        percent,
        peers: &PEERS[..peers],
        test_key,
    };
    let mut f = Box::new(Frame::new());
    home::draw(&mut *f, &h).unwrap();
    round(|x, y| RawU16::from(f.at(Point::new(x as i32, y as i32))).into_inner())
}

fn boot_screen(stage: Stage) -> Image {
    let s = screen(stage);
    let inside = |r: &rp2040_round_lcd_screen::Rect, x: u16, y: u16| {
        (r.x..r.x + r.w).contains(&x) && (r.y..r.y + r.h).contains(&y)
    };
    round(|x, y| {
        let (x, y) = (x as u16, y as u16);
        if inside(&TEXT, x, y) {
            text_rgb(s.text, x, y)
        } else if inside(&GAUGE, x, y) {
            gauge_rgb(s.step, x, y)
        } else {
            BACKGROUND
        }
    })
}

/// A 24-bit BMP of `w` x `h` pixels.
fn bmp(img: &[[u8; 3]], w: usize, h: usize) -> Vec<u8> {
    let row = (w * 3 + 3) & !3;
    let size = 54 + row * h;
    let mut b = Vec::with_capacity(size);
    b.extend_from_slice(b"BM");
    for v in [size as u32, 0, 54, 40, w as u32, h as u32] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&24u16.to_le_bytes());
    for v in [0u32, (row * h) as u32, 2835, 2835, 0, 0] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    for y in (0..h).rev() {
        let start = b.len();
        for &[r, g, bl] in &img[y * w..(y + 1) * w] {
            b.extend_from_slice(&[bl, g, r]);
        }
        b.resize(start + row, 0);
    }
    b
}

fn screens() -> Vec<(String, Image)> {
    let mut out = Vec::new();
    for (i, s) in Status::ALL.into_iter().enumerate() {
        let percent = (s == Status::Writing).then_some(37);
        out.push((
            format!("home-{i:02}-{s:?}"),
            home_screen(s, percent, 3, true),
        ));
    }
    for p in [0, 100] {
        out.push((
            format!("home-writing-{p:03}pct"),
            home_screen(Status::Writing, Some(p), 3, true),
        ));
    }
    for n in 0..=PEERS.len() {
        out.push((
            format!("home-peers-{n}"),
            home_screen(Status::Confirmed, None, n, false),
        ));
    }
    let stages = [
        ("armed", Stage::Armed),
        ("log-read", Stage::LogRead),
        ("checking", Stage::Checking),
        ("chosen-confirmed", Stage::Chosen { trial: false }),
        ("chosen-trial", Stage::Chosen { trial: true }),
    ];
    for (i, (name, st)) in stages.into_iter().enumerate() {
        out.push((format!("boot-{}-{name}", i + 1), boot_screen(st)));
    }
    out
}

fn main() {
    let dir = PathBuf::from(
        std::env::args()
            .nth(1)
            .unwrap_or_else(|| "lcd-preview".into()),
    );
    std::fs::create_dir_all(&dir).unwrap();
    let all = screens();
    let rows = all.len().div_ceil(COLUMNS);
    let (sw, sh) = (COLUMNS * (N + GAP) + GAP, rows * (N + GAP) + GAP);
    let mut sheet = vec![[0x60, 0x60, 0x60]; sw * sh];
    let mut index = String::new();
    for (k, (name, img)) in all.iter().enumerate() {
        std::fs::write(dir.join(format!("{name}.bmp")), bmp(img, N, N)).unwrap();
        let (ox, oy) = (GAP + k % COLUMNS * (N + GAP), GAP + k / COLUMNS * (N + GAP));
        for y in 0..N {
            sheet[(oy + y) * sw + ox..][..N].copy_from_slice(&img[y * N..(y + 1) * N]);
        }
        writeln!(
            index,
            "row {} column {}: {name}.bmp",
            k / COLUMNS + 1,
            k % COLUMNS + 1
        )
        .unwrap();
    }
    std::fs::write(dir.join("sheet.bmp"), bmp(&sheet, sw, sh)).unwrap();
    std::fs::write(dir.join("index.txt"), index).unwrap();
    println!("{} screens in {}", all.len(), dir.display());
}
