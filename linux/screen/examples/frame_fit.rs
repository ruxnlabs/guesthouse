//! `frame_fit [room | room-N | WxH]`: the screen's picture frame in a maximized window with a header
//! bar, holding a green frame, to measure the black bars beside it at the desktop's scale. `room` is
//! a frame the size the viewer asks the guest for (the frame's room in the screen's pixels, made even),
//! `room-N` that N pixels short both ways, `WxH` a frame of its own size, such as a guest that keeps
//! 1920x1080. With `window=WxH` second, the window is that size and not maximized, so the frame
//! starts off the screen's pixel grid as a window with a shadow does. It prints what it laid out,
//! and runs until it is ended.

#[path = "../src/viewer/screen_frame.rs"]
#[allow(dead_code, reason = "only the frame and its placing are tried here")]
mod screen_frame;

use gtk::prelude::*;
use gtk::{gdk, glib};
use screen_frame::ScreenFrame;
use std::time::Duration;

const GREEN: [u8; 4] = [0, 200, 0, 255];
const FIRST_SIZE: (i32, i32) = (16, 9);

fn green(width: i32, height: i32) -> gdk::MemoryTexture {
    let row = width as usize * 4;
    let pixels: Vec<u8> = GREEN.iter().copied().cycle().take(row * height as usize).collect();
    gdk::MemoryTexture::new(width, height, gdk::MemoryFormat::R8g8b8a8, &glib::Bytes::from_owned(pixels), row)
}

/// The size `wanted` names, once the frame's room is known.
fn frame_size(wanted: &str, room: (u32, u32)) -> (i32, i32) {
    let even = |length: u32| (length & !1) as i32;
    if wanted == "room" {
        return (even(room.0), even(room.1));
    }
    if let Some(short) = wanted.strip_prefix("room-").and_then(|n| n.parse::<i32>().ok()) {
        return (even(room.0) - short, even(room.1) - short);
    }
    let (width, height) = wanted.split_once('x').expect("room, room-N or WxH");
    (width.parse().expect("a width"), height.parse().expect("a height"))
}

fn main() -> glib::ExitCode {
    let wanted = std::env::args().nth(1).unwrap_or_else(|| "room".to_owned());
    let windowed = std::env::args().nth(2).and_then(|arg| {
        let (width, height) = arg.strip_prefix("window=")?.split_once('x')?;
        Some((width.parse::<i32>().ok()?, height.parse::<i32>().ok()?))
    });
    let app = gtk::Application::builder()
        .application_id("io.github.xnixy.Guesthouse.FrameFit")
        .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.connect_activate(move |app| {
        let picture = gtk::Picture::builder().content_fit(gtk::ContentFit::Fill).build();
        picture.set_paintable(Some(&green(FIRST_SIZE.0, FIRST_SIZE.1)));
        let frame = ScreenFrame::new(&picture, f64::from(FIRST_SIZE.0) / f64::from(FIRST_SIZE.1));
        let window = gtk::ApplicationWindow::builder().application(app).child(&frame).build();
        window.set_titlebar(Some(&gtk::HeaderBar::new()));
        match windowed {
            Some((width, height)) => window.set_default_size(width, height),
            None => window.maximize(),
        }
        window.present();
        let wanted = wanted.clone();
        glib::timeout_add_local_once(Duration::from_millis(1500), move || {
            let scale = frame.native().and_then(|native| native.surface()).map_or(1.0, |surface| surface.scale());
            let room = screen_frame::room_pixels(frame.width(), frame.height(), scale);
            let (width, height) = frame_size(&wanted, room);
            picture.set_paintable(Some(&green(width, height)));
            frame.set_frame_size(width, height);
            glib::timeout_add_local_once(Duration::from_millis(500), move || {
                let placed = frame.placed();
            let origin = frame
                .native()
                .and_then(|native| {
                    let corner = frame.compute_point(&native, &gtk::graphene::Point::zero())?;
                    let (x, y) = native.surface_transform();
                    Some((f64::from(corner.x()) + x, f64::from(corner.y()) + y))
                })
                .unwrap_or_default();
            println!("frame at {origin:?} on its surface");
                println!(
                    "scale {scale}: room {}x{} logical = {}x{} device; frame {width}x{height}; picture {}x{} at ({}, {}) logical",
                    frame.width(),
                    frame.height(),
                    room.0,
                    room.1,
                    placed.width,
                    placed.height,
                    placed.x,
                    placed.y
                );
            });
        });
    });
    app.run_with_args::<&str>(&[])
}
