//! Placing, parking and curing cells, and the work pass.

use super::native::*;
use super::state::*;
use windows_sys::Win32::Graphics::Dwm::{DWM_THUMBNAIL_PROPERTIES, DwmUpdateThumbnailProperties};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GUITHREADINFO, GetGUIThreadInfo, GetWindowPlacement, SetWindowPlacement, WINDOWPLACEMENT,
};

// the host grows the screen after 0.5 s; the new mode takes about a second more
pub const NEWCOMER_WAIT_MS: i64 = 3000;
pub const UNZOOM_FORGET_MS: i64 = 5000;
// maximized again within this of being taken out: not the user's hand
pub const ZOOM_AGAIN_MS: i64 = 700;

// ================================================================ Placement
/// Whether two rectangles, each (x, y, w, h), overlap.
pub fn hit((ax, ay, aw, ah): (i32, i32, i32, i32), (bx, by, bw, bh): (i32, i32, i32, i32)) -> bool {
    ax < bx + bw && bx < ax + aw && ay < by + bh && by < ay + ah
}

// Whether a window with no spot still waits for the screen to grow for it.
// One that has been shown already does not go out of sight again for this.
pub fn waiting(c: &Cell, now: i64) -> bool {
    !c.popup && !c.ever_placed && now - c.born_at < NEWCOMER_WAIT_MS
}

// A window a popup or dialog can be shown on site against: a shown window of the same program.
pub fn site_window(c: &Cell, b: &Cell) -> bool {
    b.src != c.src
        && (b.pid == c.pid || b.app_pid == c.pid)
        && b.active
        && !b.popup
        && b.placed
        && !b.hidden
        && !b.iconic
        && !b.on_site
}

fn in_move_size(h: Hwnd) -> bool {
    let (thread, _) = thread_process(h);
    // SAFETY: the info is a local of the size it says.
    let mut info: GUITHREADINFO = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
    // SAFETY: as above.
    (unsafe { GetGUIThreadInfo(thread, &mut info) } != 0) && (info.flags & GUI_INMOVESIZE) != 0
}

pub fn covers_screen(c: &Cell) -> bool {
    (c.frame.r - c.frame.l) >= metric(SM_CXSCREEN) && (c.frame.b - c.frame.t) >= metric(SM_CYSCREEN)
}

pub fn thumbnail_properties(dest: Rect, source: Rect, visible: bool) -> DWM_THUMBNAIL_PROPERTIES {
    DWM_THUMBNAIL_PROPERTIES {
        dwFlags: DWM_TNP_RECTDESTINATION
            | DWM_TNP_RECTSOURCE
            | DWM_TNP_OPACITY
            | DWM_TNP_VISIBLE
            | DWM_TNP_SOURCECLIENTAREAONLY,
        rcDestination: dest.win32(),
        rcSource: source.win32(),
        opacity: 255,
        fVisible: i32::from(visible),
        fSourceClientAreaOnly: 0,
    }
}

pub fn update_thumbnail(thumb: isize, properties: &DWM_THUMBNAIL_PROPERTIES) -> bool {
    // SAFETY: the properties are a local.
    unsafe { DwmUpdateThumbnailProperties(thumb, properties) == 0 }
}

impl Helper {
    // Where a popup's picture goes in the overlay to be at the same point of its window's picture as the popup really is over
    // that window: its real place, moved as far as the window's cell lies from the window (nothing for a parked window). One
    // that reaches past an edge (Word opens its dialogs 5 px above the screen, then moves them) is shown that much inside it.
    pub fn site_x(&self, c: &Cell) -> i32 {
        0.max((c.frame.l + c.in_l - self.vx + c.site_dx).min(self.ov_w - c.cell_w))
    }

    pub fn site_y(&self, c: &Cell) -> i32 {
        0.max((c.frame.t + c.in_t - self.vy + c.site_dy).min(self.ov_h - c.cell_h))
    }

    // Does a box of the given size at (x, y) collide with another cell's box? Overflow cells take no space of their own.
    pub fn collides(&self, me: Hwnd, popup: bool, x: i32, y: i32, bw: i32, bh: i32) -> bool {
        self.cells.values().any(|o| {
            // A menu that closed keeps its place only so it can come back, not against other windows. A cell on site lies over its
            // program's window and takes no space of its own either, or that window could not have its place back after a change of mode.
            // An overflow cell takes no space either, as a window under it is only hidden; a popup there would never be seen.
            if o.src == me || !o.placed || (o.overflow && !popup) || o.on_site || (o.popup && !o.active) {
                return false;
            }
            hit((x, y, bw + CELL_GAP, bh + CELL_GAP), (o.x, o.y, o.cell_w + CELL_GAP, o.cell_h + CELL_GAP))
        })
    }

    // The window's picture changed size. The cell keeps its place when the new size still fits there, otherwise
    // it keeps showing the part that fits and moves once after SettleMs (so a drag-resize moves it once, not per step).
    pub fn on_src_size(&mut self, h: Hwnd, sw: i32, sh: i32, now: i64) {
        {
            let c = &mut self.cells[h];
            c.src_w = sw;
            c.src_h = sh;
        }
        if !self.cells[h].popup {
            self.read_caption(h);
        } else {
            let c = &mut self.cells[h];
            if c.in_done {
                // a new size has new margins
                c.in_done = false;
                c.in_tries = 0;
                c.have_cand = false;
                c.in_at = now + INSET_FIRST_MS;
                c.in_l = 0;
                c.in_t = 0;
                c.in_r = 0;
                c.in_b = 0;
            } else if c.clear_wait != 0 {
                c.clear_wait = 0;
                c.in_tries = 0;
                c.in_at = now + INSET_FIRST_MS;
            }
        }
        let (ov_w, ov_h) = (self.ov_w, self.ov_h);
        let c = &mut self.cells[h];
        let want_w = (sw - c.in_l - c.in_r).min(ov_w);
        let want_h = (sh - c.in_t - c.in_b).min(ov_h);
        c.thumb_dirty = true;
        if !c.placed {
            c.cell_w = want_w;
            c.cell_h = want_h;
            return;
        }
        // it never fits "in place": it lies over its window
        if c.on_site {
            c.cell_w = want_w;
            c.cell_h = want_h;
            c.move_at = 0;
            c.placed = false;
            return;
        }
        if want_w == c.cell_w && want_h == c.cell_h && c.move_at == 0 {
            return;
        }
        let overflow = c.overflow;
        if overflow || !self.fits_in_place(h, want_w, want_h) {
            let c = &mut self.cells[h];
            c.cell_w = c.cell_w.min(want_w);
            c.cell_h = c.cell_h.min(want_h);
            c.want_w = want_w;
            c.want_h = want_h;
            c.move_at = now + SETTLE_MS;
            if c.move_at == 0 {
                c.move_at = 1;
            }
        } else {
            let c = &mut self.cells[h];
            c.cell_w = want_w;
            c.cell_h = want_h;
            c.move_at = 0;
        }
    }

    pub fn fits_in_place(&self, h: Hwnd, w: i32, height: i32) -> bool {
        let c = &self.cells[h];
        if c.x + w > self.pack_r || c.y + height > self.pack_b {
            return false;
        }
        !self.collides(h, c.popup, c.x, c.y, w, height)
    }

    // Moves cells whose resize settled. This is the only time a cell moves because of its own size.
    pub fn settle(&mut self, now: i64) {
        let (ov_w, ov_h) = (self.ov_w, self.ov_h);
        for h in self.cells.keys() {
            {
                let c = &mut self.cells[h];
                if c.move_at == 0 || now < c.move_at {
                    continue;
                }
                c.move_at = 0;
                c.thumb_dirty = true;
                // Unmaximize and HoldZoomed ask for a move with no size of their own: the window's picture is the size. A size wanted
                // before and left over made the cell that size for good, as the picture's size did not change again (the cell of
                // Word at 0x0, measured; a left-over size is the inferred cause of Word left an overflow cell once).
                if c.want_w <= 0 || c.want_h <= 0 {
                    c.want_w = (c.src_w - c.in_l - c.in_r).min(ov_w);
                    c.want_h = (c.src_h - c.in_t - c.in_b).min(ov_h);
                }
            }
            let (overflow, want_w, want_h) = {
                let c = &self.cells[h];
                (c.overflow, c.want_w, c.want_h)
            };
            let c_fits = !overflow && self.fits_in_place(h, want_w, want_h);
            let c = &mut self.cells[h];
            c.cell_w = want_w;
            c.cell_h = want_h;
            if !c_fits {
                // PlaceAll finds a new spot
                c.placed = false;
            }
        }
    }

    // First spot (top to bottom, left to right) where the cell's box fits among the cells that are already placed.
    // Candidates are the corners next to existing boxes, so cells pack against each other and the edge of the work area.
    pub fn try_spot(&mut self, h: Hwnd) -> bool {
        let (bw, bh, popup) = {
            let c = &self.cells[h];
            (c.cell_w, c.cell_h, c.popup)
        };
        let mut xs = vec![self.pack_l];
        let mut ys = vec![self.pack_t];
        for o in self.cells.values() {
            if o.src == h || !o.placed || o.overflow || o.on_site || (o.popup && !o.active) {
                continue;
            }
            xs.push(o.x + o.cell_w + CELL_GAP);
            ys.push(o.y + o.cell_h + CELL_GAP);
        }
        xs.sort_unstable();
        ys.sort_unstable();
        for &y in &ys {
            if y + bh > self.pack_b {
                break;
            }
            for &x in &xs {
                if x + bw > self.pack_r {
                    break;
                }
                if !self.collides(h, popup, x, y, bw, bh) {
                    let c = &mut self.cells[h];
                    c.x = x;
                    c.y = y;
                    c.placed = true;
                    c.overflow = false;
                    return true;
                }
            }
        }
        false
    }

    // Place a cell: a free spot; else an overflow cell at the corner of the work area that hides the cells it lies over.
    // A popup never overflows (it would hide real cells for a moment). With no free spot, which is the case whenever a window
    // fills the screen (a maximized one does, after Unzoom), it is shown where it really is (PlaceOnSite); else it has no picture.
    pub fn place_cell(&mut self, h: Hwnd) {
        self.cells[h].on_site = false;
        let (popup, in_done, owner) = {
            let c = &self.cells[h];
            (c.popup, c.in_done, c.owner)
        };
        if popup && in_done && self.place_inside(h) {
            return;
        }
        if self.try_spot(h) {
            return;
        }
        // A dialog comes up before the screen has grown for it. As an overflow cell it would hide its own program's window,
        // whose host window would go and come back over it. Where it really is, it hides nothing until the screen has grown.
        if (popup || owner != 0) && self.place_on_site(h) {
            return;
        }
        let (pack_l, pack_t) = (self.pack_l, self.pack_t);
        let c = &mut self.cells[h];
        // A window that just came gets the screen grown for it (NeedJson counts it) before it would hide the others: as an overflow
        // cell it closed every host window it lay over for the second the screen took to grow, and they opened again after (measured).
        if !c.popup && waiting(c, now()) {
            c.placed = false;
            c.overflow = false;
            return;
        }
        if !c.popup {
            c.x = pack_l;
            c.y = pack_t;
            c.placed = true;
            c.overflow = true;
        } else {
            c.placed = false;
            c.overflow = false;
        }
    }

    // The window of its own program a popup belongs to: the one its owners lead to, else the one it lies over the most.
    pub fn site_cell(&self, h: Hwnd) -> Option<Hwnd> {
        let c = &self.cells[h];
        let mut o = c.owner;
        while o != 0 {
            if let Some(oc) = self.cells.get(o)
                && site_window(c, oc)
            {
                return Some(o);
            }
            o = get_window(o, GW_OWNER);
        }
        let mut under = None;
        let mut best = 0i64;
        for b in self.cells.values() {
            if !site_window(c, b) {
                continue;
            }
            let ix = i64::from(c.frame.r.min(b.frame.r)) - i64::from(c.frame.l.max(b.frame.l));
            let iy = i64::from(c.frame.b.min(b.frame.b)) - i64::from(c.frame.t.max(b.frame.t));
            if ix > 0 && iy > 0 && ix * iy > best {
                best = ix * iy;
                under = Some(b.src);
            }
        }
        under
    }

    // A popup with no free spot is shown on site, against the window of its own program it belongs to: the one its owners lead
    // to, else the one it lies over the most. Its picture then sits at the same point of that window's cell as in the window the
    // app drew it over, so the window's host window shows it where the popup's host surface is anyway. A window that covers the
    // screen and is not parked (a maximized one Windows keeps so) counts too: the offset of its cell is taken along.
    pub fn place_on_site(&mut self, h: Hwnd) -> bool {
        let (w, height) = (self.cells[h].cell_w, self.cells[h].cell_h);
        if w <= 0 || height <= 0 || w > self.ov_w || height > self.ov_h {
            return false;
        }
        let Some(under) = self.site_cell(h) else { return false };
        let u = self.cells[under].clone();
        let (vx, vy) = (self.vx, self.vy);
        {
            let c = &mut self.cells[h];
            c.site_dx = vx + u.x - u.frame.l;
            c.site_dy = vy + u.y - u.frame.t;
            c.site_under = u.src;
        }
        let (x, y) = (self.site_x(&self.cells[h]), self.site_y(&self.cells[h]));
        let c = &mut self.cells[h];
        c.x = x;
        c.y = y;
        if !hit((c.x, c.y, w, height), (u.x, u.y, u.cell_w, u.cell_h)) {
            c.site_dx = 0;
            c.site_dy = 0;
            return false;
        }
        c.placed = true;
        c.overflow = false;
        c.on_site = true;
        true
    }

    // A popup that lies wholly over a window of its own program is shown there, over that window's picture, and not on a spot of
    // its own. DWM then draws it over the window as on a real desktop: what it lets through (a WinUI menu's acrylic, its round
    // corners, its shadow) has the window behind it and not the overlay's dark (measured: such a menu was grey with dark wedges
    // at its corners), and when it opens or closes its cell shows the window, never an empty spot. Its margins have to be known
    // first, as they say where the popup itself lies; until then it has a spot of its own, where they are measured, and a
    // second picture over its window (Preview).
    pub fn place_inside(&mut self, h: Hwnd) -> bool {
        let (x, y, placed, overflow) = {
            let c = &self.cells[h];
            (c.x, c.y, c.placed, c.overflow)
        };
        if self.place_on_site(h) {
            let c = &self.cells[h];
            if let Some(u) = self.cells.get(c.site_under)
                // not moved in from an edge of the screen
                && c.x == c.frame.l + c.in_l - self.vx + c.site_dx
                && c.y == c.frame.t + c.in_t - self.vy + c.site_dy
                && c.x >= u.x
                && c.y >= u.y
                && c.x + c.cell_w <= u.x + u.cell_w
                && c.y + c.cell_h <= u.y + u.cell_h
            {
                return true;
            }
        }
        let c = &mut self.cells[h];
        c.x = x;
        c.y = y;
        c.placed = placed;
        c.overflow = overflow;
        c.on_site = false;
        c.site_dx = 0;
        c.site_dy = 0;
        false
    }

    // Whether the window a cell on site is shown against is still there, with its cell as far from it as when it was placed.
    pub fn site_holds(&self, c: &Cell) -> bool {
        self.cells.get(c.site_under).is_some_and(|u| {
            site_window(c, u)
                && self.vx + u.x - u.frame.l == c.site_dx
                && self.vy + u.y - u.frame.t == c.site_dy
        })
    }

    pub fn place_all(&mut self) {
        // A popup shown on site goes where the popup went, and gets a free spot again if one has come up meanwhile.
        for h in self.cells.keys() {
            let c = &self.cells[h];
            if c.on_site
                && c.placed
                && c.active
                && (c.x != self.site_x(c) || c.y != self.site_y(c) || !self.site_holds(c))
            {
                self.cells[h].placed = false;
            }
        }
        // A dialog first shows up where it cannot be on site (off the screen, before its program moves it over itself), so an
        // overflow dialog tries again on each pass rather than hide its program's window until the screen has grown.
        for h in self.cells.keys() {
            let c = &self.cells[h];
            if c.overflow && c.placed && c.active && !c.popup && c.owner != 0 && self.place_on_site(h) {
                self.cells[h].thumb_dirty = true;
            }
        }
        // An overflow cell takes a free spot as soon as there is one: a window that closed, or a work area that grew after the
        // change of mode had placed every cell (the taskbar settles after WM_DISPLAYCHANGE, measured), frees one without any change
        // of mode, and the screen the windows need is then the one they have, so nothing else would place it again.
        let mut over: Vec<(i32, Hwnd)> = self
            .cells
            .values()
            .filter(|c| c.overflow && c.placed && c.active && !c.popup)
            .map(|c| (c.order, c.src))
            .collect();
        over.sort_by_key(|&(order, _)| order);
        for (_, h) in over {
            if self.try_spot(h) {
                self.cells[h].thumb_dirty = true;
            }
        }
        self.place_todo();
        if self.pack_again() {
            self.place_todo();
        }
    }

    pub fn place_todo(&mut self) {
        let mut todo: Vec<(i32, Hwnd)> =
            self.cells.values().filter(|c| !c.placed && c.active).map(|c| (c.order, c.src)).collect();
        if todo.is_empty() {
            return;
        }
        todo.sort_by_key(|&(order, _)| order);
        for (_, h) in todo {
            self.place_cell(h);
            let c = &mut self.cells[h];
            c.thumb_dirty = true;
            if c.placed {
                c.ever_placed = true;
            }
        }
    }

    // A window with no spot on a screen that has room for all of them, packed anew: the room is in pieces, left by a window
    // that closed or became smaller. The screen the windows need is worked out for a fresh packing, so it does not grow, and
    // the window stayed an overflow cell over another, whose host window was gone for good (measured: four windows on a screen
    // wide enough for them, one hidden). Every window is placed again then, in order, as after a change of mode: once for
    // the windows and the screen there are, so that one a popup keeps from its spot is not tried over and over.
    pub fn pack_again(&mut self) -> bool {
        let mut stuck = false;
        let mut all: Vec<&Cell> = Vec::new();
        for c in self.cells.values() {
            if !c.active || c.popup || c.on_site || c.cell_w <= 0 || c.cell_h <= 0 {
                continue;
            }
            all.push(c);
            if c.owner == 0 && (c.overflow || !c.placed) {
                stuck = true;
            }
        }
        if !stuck {
            return false;
        }
        all.sort_by_key(|c| c.order);
        let (w, h) = (self.pack_r - self.pack_l, self.pack_b - self.pack_t);
        let mut what = format!("{w}x{h}");
        let mut sizes = Vec::new();
        for c in &all {
            sizes.push((c.cell_w, c.cell_h));
            what.push_str(&format!(" {}:{}x{}", c.src, c.cell_w, c.cell_h));
        }
        if what == self.packed_again_for || !packs_into(&sizes, w, h) {
            return false;
        }
        let keys: Vec<Hwnd> = all.iter().map(|c| c.src).collect();
        self.packed_again_for = what;
        for k in keys {
            let c = &mut self.cells[k];
            c.placed = false;
            c.overflow = false;
            c.thumb_dirty = true;
        }
        true
    }

    // An overflow cell hides (not moves) every cell it lies over; of two overflow cells the one raised last wins.
    pub fn update_hidden(&mut self) {
        for h in self.cells.keys() {
            let a = &self.cells[h];
            let mut hid = false;
            // one on site lies over its own window by design
            if a.active && a.placed && !a.on_site {
                hid = self.cells.values().any(|b| {
                    !(b.src == a.src
                        || !b.active
                        || !b.placed
                        || !b.overflow
                        || (a.overflow && b.stamp < a.stamp))
                        && hit((a.x, a.y, a.cell_w, a.cell_h), (b.x, b.y, b.cell_w, b.cell_h))
                });
            }
            let a = &mut self.cells[h];
            if hid != a.hidden {
                a.hidden = hid;
                a.thumb_dirty = true;
            }
        }
    }

    // Writes the thumbnail properties of cells that changed. Destination = source size = cell size, so nothing is scaled.
    pub fn apply_thumbs(&mut self) {
        for h in self.cells.keys() {
            let c = &self.cells[h];
            if !c.active || c.thumb == 0 || !c.thumb_dirty {
                continue;
            }
            // keep what a minimized window last showed
            if c.iconic && c.thumb_applied {
                self.cells[h].thumb_dirty = false;
                continue;
            }
            let w = c.cell_w.min(c.src_w - c.in_l - c.in_r);
            let height = c.cell_h.min(c.src_h - c.in_t - c.in_b);
            // The source rectangle is measured from the window rectangle's corner, which on Windows 10 and 11 lies in the
            // invisible resize border, about 7 px left of what DWM calls the frame. Start at the frame, or the picture
            // sits that much to the right with the border's emptiness on its left (seen on a GPU guest).
            let ox = 0.max(c.frame.l - c.win.l) + c.in_l;
            let oy = 0.max(c.frame.t - c.win.t) + c.in_t;
            // A popup on site shows its margins too, as far as they lie over its window: its shadow, in that window's picture.
            let (mut ml, mut mt, mut mr, mut mb) = (0, 0, 0, 0);
            if c.popup
                && c.on_site
                && let Some(u) = self.cells.get(c.site_under)
            {
                ml = 0.max(c.in_l.min(c.x - u.x));
                mt = 0.max(c.in_t.min(c.y - u.y));
                mr = 0.max(c.in_r.min(u.x + u.cell_w - c.x - w));
                mb = 0.max(c.in_b.min(u.y + u.cell_h - c.y - height));
            }
            let dest = Rect { l: c.x - ml, t: c.y - mt, r: c.x + w + mr, b: c.y + height + mb };
            let source = Rect { l: ox - ml, t: oy - mt, r: ox + w + mr, b: oy + height + mb };
            let properties = thumbnail_properties(dest, source, c.placed && !c.hidden);
            if update_thumbnail(c.thumb, &properties) {
                let c = &mut self.cells[h];
                c.thumb_dirty = false;
                c.thumb_applied = true;
            }
            self.preview(h);
            self.back(h);
        }
    }

    // ================================================================ Parking
    // Moves every app window that has a cell so that its frame sits at its cell, and puts back one that has left. Left alone: popups, which
    // cannot be moved; minimized and maximized windows and ones as big as the screen, which Windows places itself; a window the user is
    // moving or sizing right now (it is put back when the user lets go); a window that is stuck; and a window that keeps leaving.
    pub fn park_all(&mut self, now: i64) {
        if self.desktop_kind != "normal" {
            return;
        }
        for h in self.cells.keys() {
            self.park(h, now);
        }
    }

    fn park(&mut self, h: Hwnd, now: i64) {
        {
            let c = &self.cells[h];
            if !c.active || c.popup || !c.placed || c.iconic || c.cloaked {
                return;
            }
            if now < c.park_after {
                return;
            }
            if (is_zoomed(h) && !c.held_zoomed) || covers_screen(c) || is_hung(h) || in_move_size(h) {
                return;
            }
        }
        // the pass may have run before the window's last move was seen
        self.read_state(h, now);
        let (vx, vy) = (self.vx, self.vy);
        let c = &mut self.cells[h];
        let (want_l, want_t) = (vx + c.x, vy + c.y);
        if c.frame.l == want_l && c.frame.t == want_t {
            c.park_tries = 0;
            return;
        }
        c.park_tries += 1;
        if c.park_tries > PARK_TRIES_MAX {
            c.park_tries = 0;
            c.park_after = now + PARK_BACKOFF_MS;
            return;
        }
        // The window rectangle reaches past the frame into the invisible border, so the corner to aim at is further out.
        let x = want_l - (c.frame.l - c.win.l);
        let y = want_t - (c.frame.t - c.win.t);
        if !c.has_orig {
            c.has_orig = true;
            c.orig_l = c.win.l;
            c.orig_t = c.win.t;
        }
        set_window_pos(h, 0, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
        c.park_after = now + PARK_SETTLE_MS;
    }

    // ================================================================ Layered cure
    // Chromium treats a window as covered, and stops painting, when a window above it fully covers it, unless that
    // window is layered. So each app window is given WS_EX_LAYERED with alpha 254 once. Only styles set here are undone.
    pub fn cure(&mut self, h: Hwnd) {
        let c = &mut self.cells[h];
        if c.popup || c.cured || c.cure_tries >= 3 {
            return;
        }
        // SetWindowLongPtr would wait for a stuck window
        if is_hung(h) {
            return;
        }
        let ex = window_long(h, GWL_EXSTYLE);
        // the app's own layered window: leave it alone
        if (ex & WS_EX_LAYERED) != 0 {
            return;
        }
        let no_caption = (c.style & WS_CAPTION) != WS_CAPTION;
        // borderless fullscreen (a game): layering could cost it direct presentation
        if no_caption && covers_screen(c) {
            return;
        }
        set_window_long(h, GWL_EXSTYLE, ex | WS_EX_LAYERED);
        set_layered_alpha(h, ALPHA_FOR_CURE);
        if (window_long(h, GWL_EXSTYLE) & WS_EX_LAYERED) != 0 {
            c.cured = true;
            c.cure_tries += 1;
        }
    }

    // A maximized window covers the whole guest screen, which hides every other cell, takes no size the host asks for, and grows
    // with the screen. So it comes out of that as a window like the others, a monitor's work area at most (the host's floor), and is
    // maximized again at the end. A borderless full screen window (a game) is left alone. One that goes back to maximized at once
    // 3 times stays maximized, but at that same size and parked like any other (Windows keeps a maximized window maximized at a
    // size and place it is given, measured with Word): left covering the screen, it hid every other window. One the user maximizes
    // again after a while is taken out of that again.
    pub fn unzoom(&mut self, h: Hwnd) {
        let now = now();
        if !is_zoomed(h) {
            let c = &mut self.cells[h];
            c.held_zoomed = false;
            if c.unzoom_tries > 0 && now - c.unzoom_at > UNZOOM_FORGET_MS {
                c.unzoom_tries = 0;
            }
            return;
        }
        if self.desktop_kind != "normal" || is_hung(h) {
            return;
        }
        if (self.cells[h].style & WS_CAPTION) != WS_CAPTION {
            return;
        }
        if self.cells[h].unzoom_tries >= 3 {
            self.hold_zoomed(h);
            return;
        }
        // A host that maximizes its own window for it is told, and the window goes back to the size it had: the host's window
        // is then maximized as its desktop does that, and asks for the size it has there. Taken out at a monitor's size instead,
        // the window was no maximized one on the host, and came out wider than the screen by what a maximized window's frame
        // has over a plain one's (measured at 125 %: 3844 on a screen of 3840, so the screen grew for it and shrank again).
        // One back in maximize as soon as it is out is the program's doing, which the old way below deals with.
        if self.host_maximizes() && now - self.cells[h].unzoom_at >= ZOOM_AGAIN_MS && self.unmaximize(h, 0, 0)
        {
            {
                let c = &mut self.cells[h];
                c.unzoom_at = now;
                c.maximized += 1;
                c.was_zoomed = (c.maximized & 1) == 1;
            }
            self.read_state(h, now);
            if self.cells[h].overflow {
                self.cells[h].placed = false;
            }
            return;
        }
        {
            let c = &mut self.cells[h];
            c.unzoom_tries += 1;
            c.unzoom_at = now;
        }
        // Its new size is read at once, so the pass places it at that size: placed at the screen's size it was an overflow
        // cell that hid every other for a pass, and the host closed their windows (measured with Word, maximized again by
        // Windows as its monitor came back).
        if let Some((w, height)) = self.unzoom_size(&self.cells[h])
            && self.unmaximize(h, w, height)
        {
            self.read_state(h, now);
            if self.cells[h].overflow {
                self.cells[h].placed = false;
            }
        }
    }

    // The size a window comes out of maximized at: its frame, a monitor's work area at most. None when it would be too small.
    pub fn unzoom_size(&self, c: &Cell) -> Option<(i32, i32)> {
        let border_w = (c.win.r - c.win.l) - (c.frame.r - c.frame.l);
        let border_h = (c.win.b - c.win.t) - (c.frame.b - c.frame.t);
        let (mut w, mut h) = (c.frame.r - c.frame.l, c.frame.b - c.frame.t);
        if self.floor_w > 0 && self.floor_h > 0 {
            let taskbar_w = 0.max(self.ov_w - (self.pack_r - self.pack_l));
            let taskbar_h = 0.max(self.ov_h - (self.pack_b - self.pack_t));
            w = w.min(self.floor_w - taskbar_w);
            h = h.min(self.floor_h - taskbar_h);
        }
        if w < MIN_CELL_SIDE || h < MIN_CELL_SIDE {
            return None;
        }
        Some((w + border_w, h + border_h))
    }

    // A window that comes larger than the host's monitor, as one whose program remembers its size from a larger monitor does,
    // is cut to the monitor before it gets a cell. The host cuts its own window to the monitor a moment later anyway, and
    // until then the window was an overflow cell over every other, whose host windows closed and opened again, on a screen
    // grown to the largest there is (measured: System Information came 4850 wide to a monitor of 1920).
    pub fn cut_to_monitor(&mut self, h: Hwnd) {
        if self.floor_w <= 0
            || self.floor_h <= 0
            || (self.cells[h].style & WS_THICKFRAME) == 0
            || is_zoomed(h)
            || is_iconic(h)
            || is_hung(h)
        {
            return;
        }
        let Some((w, height)) = self.unzoom_size(&self.cells[h]) else { return };
        let (ov_w, ov_h) = (self.ov_w, self.ov_h);
        let c = &mut self.cells[h];
        let (had_w, had_h) = (c.win.r - c.win.l, c.win.b - c.win.t);
        if w >= had_w && height >= had_h {
            return;
        }
        set_window_pos(
            h,
            0,
            0,
            0,
            w,
            height,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        );
        // Its cell is the size it will have, so the screen is not grown for the one it came with.
        c.src_w = MIN_CELL_SIDE.max(c.src_w - (had_w - w));
        c.src_h = MIN_CELL_SIDE.max(c.src_h - (had_h - height));
        c.cell_w = c.src_w.min(ov_w);
        c.cell_h = c.src_h.min(ov_h);
    }

    // A window that keeps going back to maximized is left maximized at the size it would come out at; Park then moves it like the
    // others. Windows makes it cover the screen again at each change of the screen or the work area, and this sizes it again.
    fn hold_zoomed(&mut self, h: Hwnd) {
        self.cells[h].held_zoomed = true;
        let Some((w, height)) = self.unzoom_size(&self.cells[h]) else { return };
        let c = &mut self.cells[h];
        if c.win.r - c.win.l == w && c.win.b - c.win.t == height {
            return;
        }
        set_window_pos(
            h,
            0,
            0,
            0,
            w,
            height,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        );
        c.want_w = 0;
        c.want_h = 0;
        c.away_w = 0;
        c.away_h = 0;
        c.move_at = now() + 1;
    }

    // Takes a maximized window out of that, at an outer size of w x h, or with none given at the size it had before it was
    // maximized, without the focus. Its place is the helper's to set, as for any.
    pub fn unmaximize(&mut self, h: Hwnd, w: i32, height: i32) -> bool {
        // SAFETY: the placement is a local of the size it says.
        let mut wp: WINDOWPLACEMENT = unsafe { std::mem::zeroed() };
        wp.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
        // SAFETY: as above.
        if unsafe { GetWindowPlacement(hwnd(h), &mut wp) } == 0 {
            return false;
        }
        let sized = w > 0 && height > 0;
        if sized {
            wp.rcNormalPosition.right = wp.rcNormalPosition.left + w;
            wp.rcNormalPosition.bottom = wp.rcNormalPosition.top + height;
        }
        wp.showCmd = SW_SHOWNOACTIVATE as u32;
        wp.flags = 0;
        // SAFETY: as above.
        if unsafe { SetWindowPlacement(hwnd(h), &wp) } == 0 {
            return false;
        }
        // Some windows come back at a size they keep themselves (WinForms does, measured), so the size is set again.
        if sized {
            set_window_pos(
                h,
                0,
                0,
                0,
                w,
                height,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
            );
        }
        let c = &mut self.cells[h];
        c.was_zoomed = true;
        // a size owed from before the screen changed is not this one
        c.away_w = 0;
        c.away_h = 0;
        // Settle takes the picture's size then, not one wanted before (see Settle)
        c.want_w = 0;
        c.want_h = 0;
        c.move_at = now() + 1;
        true
    }

    // Called on each scan: sets the cure on windows that qualified late, and again where an app cleared it (at most 3 times).
    pub fn keep_cured(&mut self, h: Hwnd) {
        if self.cells[h].cured {
            if (window_long(h, GWL_EXSTYLE) & WS_EX_LAYERED) != 0 {
                return;
            }
            self.cells[h].cured = false;
        }
        self.cure(h);
    }

    pub fn uncure(&mut self, h: Hwnd) {
        let c = &mut self.cells[h];
        if !c.cured {
            return;
        }
        c.cured = false;
        if !is_window(h) || is_hung(h) {
            return;
        }
        let ex = window_long(h, GWL_EXSTYLE);
        if (ex & WS_EX_LAYERED) != 0 {
            set_window_long(h, GWL_EXSTYLE, ex & !WS_EX_LAYERED);
        }
    }

    // ================================================================ Square corners
    // Windows 11 rounds a window's corners, and what lies outside the round is the overlay's dark in the window's picture: four
    // dark wedges at the corners of its host window (measured). A host window has the corners its own desktop gives it, so the
    // guest's window is asked to have square ones, and is given its rounding back when the helper lets it go. A program that
    // has a wish of its own keeps it.
    pub fn square(&mut self, h: Hwnd) {
        let c = &mut self.cells[h];
        if c.popup || c.squared {
            return;
        }
        // a dwmapi.dll from before these attributes says no
        if dwm_int(h, DWMWA_WINDOW_CORNER_PREFERENCE) != Some(DWMWCP_DEFAULT) {
            return;
        }
        if dwm_set_int(h, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND) {
            c.squared = true;
        }
    }

    pub fn unsquare(&mut self, h: Hwnd) {
        let c = &mut self.cells[h];
        if !c.squared {
            return;
        }
        c.squared = false;
        if is_window(h) {
            dwm_set_int(h, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DEFAULT);
        }
    }

    // ================================================================ Work: one coalesced pass
    pub fn work(&mut self) {
        if self.shut_down {
            return;
        }
        // held until the windows' monitor is back (see ScreenAway)
        if self.screen_away() {
            self.arm_work(HEARTBEAT_MS);
            return;
        }
        // before any window is read on a screen of another size
        self.keep_sizes();
        // a size waits for its scale to be back, or is kept after
        if self.sizes_wait_since >= 0 || now() < self.sizes_guard_until {
            self.put_sizes_back();
        }
        // Windows keeps its scale as a step from the one it recommends, which grows with the resolution: a larger screen took
        // Windows from 100 % to 150 % by itself (measured, 6144x1300). The scale changes only when the host asks, so the one it had
        // when the helper started is kept until then.
        if !self.scale_taken {
            self.scale_taken = true;
            if self.wanted_percent == 0 {
                self.wanted_percent = self.percent_now();
            }
            // kept as the lowest step (see SetScale)
            if self.wanted_percent == super::display::DPI_STEPS[0] {
                let _ = self.set_scale(self.wanted_percent);
            }
        }
        let now = now();
        // Windows keeps its scale as a step from the one it recommends, and a new mode can move that one: for a moment Windows
        // is at another scale, and setting it back from inside the message that says so did not always hold (measured: the host
        // saw 175 % after a wider screen and asked for 125 % again). So it is looked at for a while after, and the host is not
        // told of the moment between (Held).
        if now < self.scale_watch_until
            && self.wanted_percent > 0
            && self.percent_now() != self.wanted_percent
        {
            self.keep_scale();
            self.hold(now + SCALE_SETTLE_MS);
        }
        if self.scan_due {
            self.scan_due = false;
            self.scan(now);
        }
        let mut next = self.fast_pass(now);
        self.settle(now);
        self.place_all();
        self.update_hidden();
        self.apply_thumbs();
        self.measure_insets(now);
        for h in self.cells.keys() {
            let c = &self.cells[h];
            if c.pre != 0 && c.in_done && now >= c.pre_until {
                self.drop_preview(h);
            }
        }
        self.compute_parents();
        self.park_all(now);
        self.layout_step();
        self.release_held(now);
        if self.held_back {
            let r = (if self.hold_until > now { self.hold_until - now } else { 100 }).max(10);
            next = next.min(r);
        }
        if !self.waiting_launches.is_empty() {
            next = next.min((self.launch_by - now).max(10));
        }
        if (now < self.scale_watch_until || self.sizes_wait_since >= 0 || now < self.sizes_guard_until)
            && next > 50
        {
            next = 50;
        }
        self.read_percent = self.percent_now();
        for c in self.cells.values() {
            if c.move_at != 0 {
                next = next.min((c.move_at - now).max(1));
            }
            // not 1 ms: a size noted for a window that is not looked at stays past its time
            if c.away_w > 0 {
                next = next.min((c.away_until - now).clamp(10, super::display::PUT_BACK_STEP_MS));
            }
            if c.park_after > now {
                next = next.min(c.park_after - now);
            }
            if c.active && !c.placed && waiting(c, now) {
                next = next.min((c.born_at + NEWCOMER_WAIT_MS - now).max(1));
            }
            // Only as long as Still waits at the most: a window the host is not told of for another reason is not looked at a hundred times a second.
            if c.active && !c.popup && !c.told && now - c.born_at <= super::link::NEW_SIZE_MOST_MS {
                next = next.min((c.still_at + super::link::NEW_SIZE_STILL_MS - now).max(10));
            }
            if c.pre != 0 && c.in_done {
                next = next.min((c.pre_until - now).max(10));
            }
            // never a timer of 1 ms for a popup that has no place
            if !c.in_done && c.active && c.popup && c.placed && c.thumb != 0 {
                next = next.min((c.in_at - now).max(10));
            }
        }
        if next != i64::from(i32::MAX) {
            self.arm_work(next);
        }
    }

    // Handles cells flagged by location and name events without a full scan. Returns ms until a deferred title is due.
    fn fast_pass(&mut self, now: i64) -> i64 {
        let mut next = i64::from(i32::MAX);
        let fg = foreground_window();
        for h in self.cells.keys() {
            let c = &mut self.cells[h];
            if !c.active {
                continue;
            }
            c.fg = c.src == fg;
            // owed its size: looked at each pass, until the wait is over
            if c.away_w > 0 {
                if now >= c.away_until {
                    c.away_w = 0;
                    c.away_h = 0;
                }
                c.loc_dirty = true;
            }
            // maximized: out of it before it is placed
            if c.loc_dirty {
                c.loc_dirty = false;
                self.read_state(h, now);
                if !self.cells[h].popup {
                    self.unzoom(h);
                }
            }
            let c = &mut self.cells[h];
            if c.name_dirty {
                let since = now - c.title_at;
                if since >= TITLE_MS {
                    c.title = text_of(c.src);
                    c.title_at = now;
                    c.name_dirty = false;
                } else {
                    // title changes at most once per TitleMs
                    next = next.min(TITLE_MS - since);
                }
            }
        }
        next
    }

    // The nearest owner of a window that is an app window here: the host keeps a dialog over its program's window.
    pub fn owner_cell_of(&self, c: &Cell) -> Hwnd {
        let mut o = c.owner;
        let mut depth = 0;
        while o != 0 && depth < 8 {
            if self.cells.get(o).is_some_and(|oc| oc.active && !oc.popup) {
                return o;
            }
            o = get_window(o, GW_OWNER);
            depth += 1;
        }
        0
    }
}

// Whether boxes of these sizes, in this order, all find a spot in a pack area of w x h, by the same rule as TrySpot: the first
// spot, top to bottom and left to right, among the corners next to boxes already placed.
pub fn packs_into(sizes: &[(i32, i32)], w: i32, h: i32) -> bool {
    let mut placed: Vec<(i32, i32, i32, i32)> = Vec::new();
    for &(sw, sh) in sizes {
        let mut xs = vec![0];
        let mut ys = vec![0];
        for b in &placed {
            xs.push(b.0 + b.2 + CELL_GAP);
            ys.push(b.1 + b.3 + CELL_GAP);
        }
        xs.sort_unstable();
        ys.sort_unstable();
        let mut found = None;
        'rows: for &y in &ys {
            if y + sh > h {
                break;
            }
            for &x in &xs {
                if x + sw > w {
                    break;
                }
                let blocked = placed.iter().any(|b| {
                    hit((x, y, sw + CELL_GAP, sh + CELL_GAP), (b.0, b.1, b.2 + CELL_GAP, b.3 + CELL_GAP))
                });
                if !blocked {
                    found = Some((x, y, sw, sh));
                    break 'rows;
                }
            }
        }
        match found {
            Some(spot) => placed.push(spot),
            None => return false,
        }
    }
    true
}
