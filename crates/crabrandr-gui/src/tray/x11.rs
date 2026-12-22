//! The connection side of the tray: the icon window and its XEmbed docking, the menu window
//! with its grabs, and the events of both. One thread does all of it; what may take long
//! (reading the list, applying) runs on threads of their own, which wake it with a client
//! message.

use std::{
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use anyhow::Context;
use x11rb::{
    COPY_DEPTH_FROM_PARENT, CURRENT_TIME, NONE,
    connection::{Connection, RequestConnection},
    protocol::{
        Event,
        randr::ConnectionExt as _,
        xproto::{
            AtomEnum, BackPixmap, ButtonPressEvent, ChangeWindowAttributesAux, ClientMessageEvent,
            ColormapAlloc, ConfigureWindowAux, ConnectionExt, CreateGCAux, CreateWindowAux,
            EventMask, GrabMode, GrabStatus, ImageFormat, ImageOrder, PropMode, StackMode,
            VisualClass, Window, WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

use super::{
    Listing, Program, Programs,
    dock::{Dock, Step},
    icon as glyph,
    menu::{self, Action, Entry, Rect},
    render::{self, Layout, Renderer},
};
use crate::scale;
use crate::session::Session;

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        MANAGER,
        _NET_SYSTEM_TRAY_OPCODE,
        _XEMBED_INFO,
        _NET_SYSTEM_TRAY_VISUAL,
        _NET_WM_NAME,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_POPUP_MENU,
        UTF8_STRING,
        _CRABRANDR_TRAY_WAKE,
    }
}

/// `SYSTEM_TRAY_REQUEST_DOCK`.
const REQUEST_DOCK: u32 = 0;
/// The icon's size before a tray resizes it.
const ICON: u16 = 22;

const ESCAPE: u32 = 0xff1b;
const RETURN: u32 = 0xff0d;
const KEYPAD_ENTER: u32 = 0xff8d;
const UP: u32 = 0xff52;
const DOWN: u32 = 0xff54;
const SPACE: u32 = 0x20;

/// What a worker thread has to say.
enum Done {
    Listed(Listing),
    Performed(Result<Vec<String>, String>),
}

/// How the icon's background is transparent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backdrop {
    /// A window with an alpha channel, in a bar that has a compositor: the pixels carry
    /// their alpha.
    Alpha,
    /// Without a compositor the alpha channel is not looked at. The window takes the
    /// bar's background (`ParentRelative`), which is read back, and the icon is blended
    /// over it by the program.
    Blended,
}

struct Icon {
    window: Window,
    width: u16,
    height: u16,
    /// A graphics context for the window's depth.
    gc: u32,
    depth: u8,
    backdrop: Backdrop,
    colormap: Option<u32>,
}

struct Menu {
    window: Window,
    entries: Vec<Entry>,
    layout: Layout,
    selected: Option<usize>,
    listing: Listing,
    /// The window's width and height, at most the monitor's.
    size: (u32, u32),
    /// How far down the menu the window starts.
    scroll: u32,
}

struct Tray {
    x: Arc<RustConnection>,
    atoms: Atoms,
    screen: usize,
    root: Window,
    /// `_NET_SYSTEM_TRAY_S<screen>`.
    selection: u32,
    /// `_NET_WM_CM_S<screen>`, owned by a compositing manager.
    compositor: u32,
    /// Colour of the icon (R-TRAY-3).
    colour: [u8; 3],
    /// Owns `_CRABRANDR_TRAY_S<screen>` and takes the wake-up messages.
    own: Window,
    gc: u32,
    dock: Dock,
    icon: Option<Icon>,
    menu: Option<Menu>,
    renderer: Renderer,
    session: Arc<Session>,
    programs: Programs,
    done: (mpsc::Sender<Done>, mpsc::Receiver<Done>),
    listing: bool,
    applying: Option<thread::JoinHandle<()>>,
}

pub(super) fn run(
    session: Arc<Session>,
    programs: Programs,
    scale: Option<f64>,
) -> anyhow::Result<()> {
    let colour = session.tray_icon_color;
    let (x, screen) = x11rb::connect(None).context("cannot connect to the X server")?;
    let x = Arc::new(x);
    let atoms = Atoms::new(&x)?.reply()?;
    let setup = x.setup();
    let root = setup.roots[screen].root;
    anyhow::ensure!(
        matches!(setup.roots[screen].root_depth, 24 | 32),
        "the tray needs a display with 24 bit colour"
    );

    let own = x.generate_id()?;
    x.create_window(
        0,
        own,
        root,
        -1,
        -1,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        NONE,
        &CreateWindowAux::new(),
    )?;
    // One tray icon a screen, however often the program is started.
    let marker = intern(&x, &format!("_CRABRANDR_TRAY_S{screen}"))?;
    x.grab_server()?;
    let free = x.get_selection_owner(marker)?.reply()?.owner == NONE;
    if free {
        x.set_selection_owner(own, marker, CURRENT_TIME)?;
    }
    x.ungrab_server()?;
    x.flush()?;
    if !free {
        return Ok(());
    }

    let renderer = Renderer::new(menu_dpi(&x, root, scale, session.gui_scale)?)
        .context("no font to draw the menu with")?;
    let gc = x.generate_id()?;
    x.create_gc(gc, root, &CreateGCAux::new())?;
    // `MANAGER` messages go to the root window. Asked for before the owner is, so that a
    // tray that appears in between is not missed.
    x.change_window_attributes(
        root,
        &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
    )?;
    let selection = intern(&x, &format!("_NET_SYSTEM_TRAY_S{screen}"))?;
    let compositor = intern(&x, &format!("_NET_WM_CM_S{screen}"))?;

    let mut tray = Tray {
        x,
        atoms,
        screen,
        root,
        selection,
        compositor,
        colour,
        own,
        gc,
        dock: Dock::default(),
        icon: None,
        menu: None,
        renderer,
        session,
        programs,
        done: mpsc::channel(),
        listing: false,
        applying: None,
    };
    let owner = tray.owner()?;
    let steps = tray.dock.start(owner);
    tray.carry_out(steps)?;
    let result = tray.serve();
    // An apply under way ends on its own terms, not with this thread.
    if let Some(applying) = tray.applying.take() {
        let _ = applying.join();
    }
    result
}

fn intern(x: &RustConnection, name: &str) -> anyhow::Result<u32> {
    Ok(x.intern_atom(false, name.as_bytes())?.reply()?.atom)
}

/// The DPI the menu is drawn for (R-GUI-7), the same scale as the windows'.
fn menu_dpi(
    x: &RustConnection,
    root: Window,
    cli: Option<f64>,
    config: Option<f64>,
) -> anyhow::Result<f32> {
    let resources = x
        .get_property(
            false,
            root,
            AtomEnum::RESOURCE_MANAGER,
            AtomEnum::STRING,
            0,
            1 << 16,
        )?
        .reply()?;
    Ok(scale::menu_dpi(
        cli,
        config,
        &String::from_utf8_lossy(&resources.value),
    ))
}

impl Tray {
    /// Handles events until the connection ends. Errors of single requests, about windows
    /// a tray has destroyed meanwhile, arrive as events and are left.
    fn serve(&mut self) -> anyhow::Result<()> {
        loop {
            self.x.flush()?;
            let event = self
                .x
                .wait_for_event()
                .context("lost the connection to the X server")?;
            match event {
                Event::SelectionClear(event) if event.owner == self.own => return Ok(()),
                event => self.handle(event)?,
            }
        }
    }

    fn handle(&mut self, event: Event) -> anyhow::Result<()> {
        let icon = self.icon.as_ref().map(|icon| icon.window);
        let menu = self.menu.as_ref().map(|menu| menu.window);
        match event {
            Event::ClientMessage(event) if event.type_ == self.atoms.MANAGER => {
                let data = event.data.as_data32();
                if data[1] == self.selection {
                    let steps = self.dock.announced(data[2]);
                    self.carry_out(steps)?;
                }
            }
            Event::ClientMessage(event) if event.type_ == self.atoms._CRABRANDR_TRAY_WAKE => {
                while let Ok(done) = self.done.1.try_recv() {
                    self.finished(done)?;
                }
            }
            Event::ReparentNotify(event)
                if Some(event.window) == icon && event.parent != self.root =>
            {
                self.dock.embedded();
                // A window takes its parent's background only when their depths agree,
                // which is certain only once it has been put into the bar.
                let blended = self
                    .icon
                    .as_ref()
                    .is_some_and(|icon| icon.backdrop == Backdrop::Blended);
                if blended {
                    self.x.change_window_attributes(
                        event.window,
                        &ChangeWindowAttributesAux::new()
                            .background_pixmap(u32::from(BackPixmap::PARENT_RELATIVE)),
                    )?;
                }
            }
            // Handed back to the root window: the tray is closing or drops its icons.
            Event::ReparentNotify(event)
                if Some(event.window) == icon && event.parent == self.root =>
            {
                self.lost()?;
            }
            Event::DestroyNotify(event)
                if Some(event.window) == icon || Some(event.window) == self.dock.manager() =>
            {
                self.lost()?;
            }
            Event::ConfigureNotify(event) if Some(event.window) == icon => {
                if let Some(icon) = &mut self.icon {
                    (icon.width, icon.height) = (event.width, event.height);
                }
                self.draw_icon()?;
            }
            Event::Expose(event) if Some(event.window) == icon && event.count == 0 => {
                self.draw_icon()?;
            }
            Event::Expose(event) if Some(event.window) == menu && event.count == 0 => {
                self.draw_menu()?;
            }
            // While the menu holds the grab, every press is one on the menu window, also
            // one outside it.
            Event::ButtonPress(event) if menu.is_some() => self.pressed_in_menu(event)?,
            Event::ButtonPress(event) if Some(event.event) == icon => match event.detail {
                1 => self.open(Program::Chooser)?,
                3 => self.list()?,
                _ => {}
            },
            Event::MotionNotify(event) if Some(event.event) == menu => {
                let (x, y) = (i32::from(event.event_x), i32::from(event.event_y));
                let row = self.row_at(x, y);
                self.select(row)?;
            }
            Event::KeyPress(event) if menu.is_some() => self.key(event.detail)?,
            _ => {}
        }
        Ok(())
    }

    fn owner(&self) -> anyhow::Result<Option<Window>> {
        let owner = self.x.get_selection_owner(self.selection)?.reply()?.owner;
        Ok((owner != NONE).then_some(owner))
    }

    fn lost(&mut self) -> anyhow::Result<()> {
        self.close_menu()?;
        let owner = self.owner()?;
        let steps = self.dock.lost(owner, Instant::now());
        self.carry_out(steps)
    }

    fn carry_out(&mut self, steps: Vec<Step>) -> anyhow::Result<()> {
        for step in steps {
            match step {
                Step::Drop => {
                    if let Some(icon) = self.icon.take() {
                        self.x.destroy_window(icon.window)?;
                        self.x.free_gc(icon.gc)?;
                        if let Some(colormap) = icon.colormap {
                            self.x.free_colormap(colormap)?;
                        }
                    }
                }
                Step::Dock(manager) => self.dock_with(manager)?,
            }
        }
        Ok(())
    }

    fn dock_with(&mut self, manager: Window) -> anyhow::Result<()> {
        // So that its end is noticed. It may be gone already; then there is no tray.
        let watched = self
            .x
            .change_window_attributes(
                manager,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
            )?
            .check();
        if watched.is_err() {
            return Ok(());
        }
        let window = self.x.generate_id()?;
        let events = EventMask::EXPOSURE | EventMask::BUTTON_PRESS | EventMask::STRUCTURE_NOTIFY;
        // The window has the visual the tray manager names with `_NET_SYSTEM_TRAY_VISUAL`
        // (System Tray protocol), else the root's.
        let (depth, backdrop, colormap) = match self.tray_visual(manager)? {
            Some((depth, visual)) => {
                let colormap = self.x.generate_id()?;
                self.x
                    .create_colormap(ColormapAlloc::NONE, colormap, self.root, visual)?;
                let backdrop = if depth == 32 && self.composited()? {
                    Backdrop::Alpha
                } else {
                    Backdrop::Blended
                };
                let aux = CreateWindowAux::new()
                    .border_pixel(0)
                    .background_pixel(0)
                    .colormap(colormap)
                    .event_mask(events);
                self.x.create_window(
                    depth,
                    window,
                    self.root,
                    0,
                    0,
                    ICON,
                    ICON,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    visual,
                    &aux,
                )?;
                (depth, backdrop, Some(colormap))
            }
            None => {
                let depth = self.x.setup().roots[self.screen].root_depth;
                let aux = CreateWindowAux::new()
                    .background_pixel(0)
                    .event_mask(events);
                self.x.create_window(
                    COPY_DEPTH_FROM_PARENT,
                    window,
                    self.root,
                    0,
                    0,
                    ICON,
                    ICON,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    0,
                    &aux,
                )?;
                (depth, Backdrop::Blended, None)
            }
        };
        let gc = self.x.generate_id()?;
        self.x.create_gc(gc, window, &CreateGCAux::new())?;
        self.name(window)?;
        // Version 0, and mapped by the tray.
        self.x.change_property32(
            PropMode::REPLACE,
            window,
            self.atoms._XEMBED_INFO,
            self.atoms._XEMBED_INFO,
            &[0, 1],
        )?;
        let request = ClientMessageEvent::new(
            32,
            manager,
            self.atoms._NET_SYSTEM_TRAY_OPCODE,
            [CURRENT_TIME, REQUEST_DOCK, window, 0, 0],
        );
        self.x
            .send_event(false, manager, EventMask::NO_EVENT, request)?;
        self.icon = Some(Icon {
            window,
            width: ICON,
            height: ICON,
            gc,
            depth,
            backdrop,
            colormap,
        });
        Ok(())
    }

    fn name(&self, window: Window) -> anyhow::Result<()> {
        self.x.change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"crabrandr-tray\0crabrandr-tray\0",
        )?;
        for (property, kind) in [
            (u32::from(AtomEnum::WM_NAME), u32::from(AtomEnum::STRING)),
            (self.atoms._NET_WM_NAME, self.atoms.UTF8_STRING),
        ] {
            self.x
                .change_property8(PropMode::REPLACE, window, property, kind, b"crabrandr")?;
        }
        Ok(())
    }

    /// The depth and id of the visual that the tray manager names with
    /// `_NET_SYSTEM_TRAY_VISUAL`, when it is a 24 or 32 bit one with the usual masks that
    /// this screen has and is not the root's own.
    fn tray_visual(&self, manager: Window) -> anyhow::Result<Option<(u8, u32)>> {
        let property = self
            .x
            .get_property(
                false,
                manager,
                self.atoms._NET_SYSTEM_TRAY_VISUAL,
                AtomEnum::VISUALID,
                0,
                1,
            )?
            .reply();
        let Some(id) = property
            .ok()
            .and_then(|p| p.value32().and_then(|mut v| v.next()))
        else {
            return Ok(None);
        };
        let screen = &self.x.setup().roots[self.screen];
        let found = screen
            .allowed_depths
            .iter()
            .filter(|d| matches!(d.depth, 24 | 32))
            .flat_map(|d| d.visuals.iter().map(move |v| (d.depth, v)))
            .find(|(_, v)| {
                v.visual_id == id
                    && v.visual_id != screen.root_visual
                    && v.class == VisualClass::TRUE_COLOR
                    && (v.red_mask, v.green_mask, v.blue_mask) == (0xff0000, 0xff00, 0xff)
            });
        Ok(found.map(|(depth, v)| (depth, v.visual_id)))
    }

    /// A compositing manager runs, so that alpha is taken into account.
    fn composited(&self) -> anyhow::Result<bool> {
        let owner = self.x.get_selection_owner(self.compositor)?.reply()?.owner;
        Ok(owner != NONE)
    }

    fn draw_icon(&mut self) -> anyhow::Result<()> {
        let Some(icon) = &self.icon else {
            return Ok(());
        };
        let Some(pixmap) = glyph::icon(u32::from(icon.width), u32::from(icon.height), self.colour)
        else {
            return Ok(());
        };
        let msb = self.x.setup().image_byte_order == ImageOrder::MSB_FIRST;
        let bytes = match icon.backdrop {
            Backdrop::Alpha => render::argb_bytes(pixmap.pixels(), msb),
            Backdrop::Blended => {
                // Paints the bar's background again and reads it, so that what is drawn
                // over it is blended with the bar and not with an earlier drawing.
                self.x
                    .clear_area(false, icon.window, 0, 0, icon.width, icon.height)?;
                let behind = self
                    .x
                    .get_image(
                        ImageFormat::Z_PIXMAP,
                        icon.window,
                        0,
                        0,
                        icon.width,
                        icon.height,
                        !0,
                    )?
                    .reply()
                    .map(|image| image.data)
                    .unwrap_or_default();
                let flat = render::over_background(pixmap.pixels(), &behind, msb);
                if icon.depth == 32 {
                    render::argb_bytes(&flat, msb)
                } else {
                    render::server_bytes(&flat, msb)
                }
            }
        };
        self.put(icon.window, icon.gc, icon.depth, pixmap.width(), &bytes)
    }

    fn draw_menu(&mut self) -> anyhow::Result<()> {
        let Some(menu) = &self.menu else {
            return Ok(());
        };
        let pixmap = self
            .renderer
            .menu(&menu.entries, &menu.layout, menu.selected)
            .and_then(|whole| {
                let (width, height) = menu.size;
                self.renderer.visible(&whole, width, height, menu.scroll)
            });
        match pixmap {
            Some(pixmap) => {
                let setup = self.x.setup();
                let depth = setup.roots[self.screen].root_depth;
                let bytes = render::server_bytes(
                    pixmap.pixels(),
                    setup.image_byte_order == ImageOrder::MSB_FIRST,
                );
                self.put(menu.window, self.gc, depth, pixmap.width(), &bytes)
            }
            None => Ok(()),
        }
    }

    /// Draws `bytes`, rows `width` pixels wide as the server takes them, at the window's
    /// top left, in as many requests as the server's limit on their length asks for.
    fn put(
        &self,
        window: Window,
        gc: u32,
        depth: u8,
        width: u32,
        bytes: &[u8],
    ) -> anyhow::Result<()> {
        let line = width as usize * 4;
        let rows = (self.x.maximum_request_bytes().saturating_sub(64) / line).max(1);
        for (index, strip) in bytes.chunks(rows * line).enumerate() {
            self.x.put_image(
                ImageFormat::Z_PIXMAP,
                window,
                gc,
                u16::try_from(width)?,
                u16::try_from(strip.len() / line)?,
                0,
                i16::try_from(index * rows)?,
                0,
                depth,
                strip,
            )?;
        }
        Ok(())
    }

    /// Runs `work` on a thread of its own and wakes the event loop with what it says.
    fn spawn(
        &self,
        work: impl FnOnce(&Session) -> Done + Send + 'static,
    ) -> thread::JoinHandle<()> {
        let (x, session, done) = (
            Arc::clone(&self.x),
            Arc::clone(&self.session),
            self.done.0.clone(),
        );
        let wake = ClientMessageEvent::new(32, self.own, self.atoms._CRABRANDR_TRAY_WAKE, [0; 5]);
        let own = self.own;
        thread::spawn(move || {
            let _ = done.send(work(&session));
            // Fails only when the connection is gone, and the loop with it.
            let _ = x.send_event(false, own, EventMask::NO_EVENT, wake);
            let _ = x.flush();
        })
    }

    /// Reads what the menu shows; it opens when that is there.
    fn list(&mut self) -> anyhow::Result<()> {
        if !self.listing {
            self.listing = true;
            self.spawn(|session| Done::Listed(Listing::read(session)));
        }
        Ok(())
    }

    fn busy(&self) -> bool {
        self.applying.as_ref().is_some_and(|a| !a.is_finished())
    }

    fn finished(&mut self, done: Done) -> anyhow::Result<()> {
        match done {
            Done::Listed(listing) => {
                self.listing = false;
                let entries = menu::entries(&listing.choices, &listing.daemon, self.busy());
                self.show(entries, listing)?;
            }
            Done::Performed(Ok(warnings)) if warnings.is_empty() => {}
            Done::Performed(result) => {
                let lines = match result {
                    Ok(warnings) => warnings,
                    Err(error) => vec![error],
                };
                for line in &lines {
                    eprintln!("crabrandr-gui: {line}");
                }
                self.tell(lines)?;
            }
        }
        Ok(())
    }

    /// A menu that is only read: what went wrong (R-Q-6).
    fn tell(&mut self, lines: Vec<String>) -> anyhow::Result<()> {
        let entries = lines.iter().flat_map(|line| menu::note(line)).collect();
        let listing = Listing {
            choices: Err(String::new()),
            daemon: menu::Daemon::Absent,
        };
        self.show(entries, listing)
    }

    /// Where the icon is, on the root window.
    fn icon_rect(&self) -> anyhow::Result<Option<Rect>> {
        let Some(icon) = &self.icon else {
            return Ok(None);
        };
        // A tray that is closing may have destroyed it already.
        let Ok(at) = self
            .x
            .translate_coordinates(icon.window, self.root, 0, 0)?
            .reply()
        else {
            return Ok(None);
        };
        Ok(Some(Rect {
            x: at.dst_x.into(),
            y: at.dst_y.into(),
            width: icon.width.into(),
            height: icon.height.into(),
        }))
    }

    fn monitors(&self) -> anyhow::Result<Vec<Rect>> {
        let monitors = self
            .x
            .randr_get_monitors(self.root, true)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.monitors)
            .unwrap_or_default();
        let mut found: Vec<Rect> = monitors
            .iter()
            .map(|m| Rect {
                x: m.x.into(),
                y: m.y.into(),
                width: m.width.into(),
                height: m.height.into(),
            })
            .collect();
        // Without RandR monitors the screen is one.
        let screen = &self.x.setup().roots[self.screen];
        let size = self.x.get_geometry(screen.root)?.reply()?;
        if found.is_empty() {
            found.push(Rect {
                x: 0,
                y: 0,
                width: size.width.into(),
                height: size.height.into(),
            });
        }
        Ok(found)
    }

    fn show(&mut self, entries: Vec<Entry>, listing: Listing) -> anyhow::Result<()> {
        self.close_menu()?;
        // The icon may have gone while the list was read.
        let Some(icon) = self.icon_rect()? else {
            return Ok(());
        };
        let layout = self.renderer.layout(&entries);
        let monitor = menu::monitor_of(icon, &self.monitors()?).context("no monitor")?;
        let size = layout.window(monitor.width, monitor.height);
        let (width, height) = (i32::try_from(size.0)?, i32::try_from(size.1)?);
        let (left, top) = menu::place(icon, width, height, monitor);
        let window = self.x.generate_id()?;
        let black = self.x.setup().roots[self.screen].black_pixel;
        self.x.create_window(
            COPY_DEPTH_FROM_PARENT,
            window,
            self.root,
            left.try_into()?,
            top.try_into()?,
            width.try_into()?,
            height.try_into()?,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new()
                .background_pixel(black)
                .override_redirect(1)
                .event_mask(EventMask::EXPOSURE | EventMask::KEY_PRESS),
        )?;
        self.name(window)?;
        self.x.change_property32(
            PropMode::REPLACE,
            window,
            self.atoms._NET_WM_WINDOW_TYPE,
            AtomEnum::ATOM,
            &[self.atoms._NET_WM_WINDOW_TYPE_POPUP_MENU],
        )?;
        self.x.map_window(window)?;
        self.x.configure_window(
            window,
            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        )?;
        self.menu = Some(Menu {
            window,
            entries,
            layout,
            selected: None,
            listing,
            size,
            scroll: 0,
        });
        // Without the pointer a click elsewhere could not close it: then there is no menu.
        if !self.grab(window)? {
            eprintln!("crabrandr-gui: another program holds the pointer; no menu");
            self.close_menu()?;
        }
        Ok(())
    }

    /// Takes the pointer and, where it can, the keyboard. Another program's grab, such as
    /// that of a key binding still held, is waited for briefly.
    fn grab(&self, window: Window) -> anyhow::Result<bool> {
        let mask = EventMask::BUTTON_PRESS | EventMask::POINTER_MOTION;
        for _ in 0..20 {
            let pointer = self
                .x
                .grab_pointer(
                    false,
                    window,
                    mask,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                    NONE,
                    NONE,
                    CURRENT_TIME,
                )?
                .reply()?;
            if pointer.status == GrabStatus::SUCCESS {
                // Escape and the arrows need it; without it the menu works by pointer.
                self.x
                    .grab_keyboard(
                        false,
                        window,
                        CURRENT_TIME,
                        GrabMode::ASYNC,
                        GrabMode::ASYNC,
                    )?
                    .reply()?;
                return Ok(true);
            }
            thread::sleep(Duration::from_millis(10));
        }
        Ok(false)
    }

    fn close_menu(&mut self) -> anyhow::Result<()> {
        if let Some(menu) = self.menu.take() {
            self.x.ungrab_pointer(CURRENT_TIME)?;
            self.x.ungrab_keyboard(CURRENT_TIME)?;
            self.x.destroy_window(menu.window)?;
        }
        Ok(())
    }

    fn row_at(&self, x: i32, y: i32) -> Option<usize> {
        let menu = self.menu.as_ref()?;
        menu.layout
            .row_in_window((x, y), menu.size, menu.scroll)
            .filter(|&row| menu.entries[row].action.is_some())
    }

    /// Moves the menu by a row, `down` or up; the row then under the pointer, if it is on
    /// the menu, is the selected one.
    fn scroll(&mut self, down: bool, pointer: Option<(i32, i32)>) -> anyhow::Result<()> {
        let Some(menu) = &mut self.menu else {
            return Ok(());
        };
        menu.scroll = menu.layout.scrolled(menu.scroll, down, menu.size.1);
        let (width, height) = (menu.size.0 as i32, menu.size.1 as i32);
        let over = pointer.filter(|&(x, y)| (0..width).contains(&x) && (0..height).contains(&y));
        if let Some((x, y)) = over {
            let row = self.row_at(x, y);
            if let Some(menu) = &mut self.menu {
                menu.selected = row;
            }
        }
        self.draw_menu()
    }

    fn select(&mut self, row: Option<usize>) -> anyhow::Result<()> {
        match &mut self.menu {
            Some(menu) if menu.selected != row => {
                menu.selected = row;
                self.draw_menu()
            }
            _ => Ok(()),
        }
    }

    /// Selects `row` and moves the menu so that it is seen.
    fn reveal(&mut self, row: usize) -> anyhow::Result<()> {
        let Some(menu) = &mut self.menu else {
            return Ok(());
        };
        menu.selected = Some(row);
        menu.scroll = menu
            .layout
            .reveal(&menu.entries, row, menu.scroll, menu.size.1);
        self.draw_menu()
    }

    fn pressed_in_menu(&mut self, event: ButtonPressEvent) -> anyhow::Result<()> {
        let (x, y) = (i32::from(event.event_x), i32::from(event.event_y));
        match event.detail {
            1..=3 => {}
            // The wheel, which moves a menu taller than the monitor.
            4 | 5 => return self.scroll(event.detail == 5, Some((x, y))),
            _ => return Ok(()),
        }
        let Some(menu) = &self.menu else {
            return Ok(());
        };
        let size = Rect {
            x: 0,
            y: 0,
            width: menu.size.0 as i32,
            height: menu.size.1 as i32,
        };
        // A menu with nothing to pick is a message: any click dismisses it.
        if !size.contains(x, y) || menu.entries.iter().all(|e| e.action.is_none()) {
            return self.close_menu();
        }
        match self.row_at(x, y) {
            Some(row) => self.activate(row),
            None => Ok(()),
        }
    }

    fn key(&mut self, keycode: u8) -> anyhow::Result<()> {
        let mapping = self.x.get_keyboard_mapping(keycode, 1)?.reply()?;
        let Some(menu) = &self.menu else {
            return Ok(());
        };
        match mapping.keysyms.first().copied() {
            Some(ESCAPE) => self.close_menu(),
            Some(key @ (UP | DOWN)) => {
                match menu::step(&menu.entries, menu.selected, key == DOWN) {
                    Some(row) => self.reveal(row),
                    // A message: the keys move it.
                    None => self.scroll(key == DOWN, None),
                }
            }
            Some(RETURN | KEYPAD_ENTER | SPACE) => match menu.selected {
                Some(row) => self.activate(row),
                None => Ok(()),
            },
            _ => Ok(()),
        }
    }

    fn activate(&mut self, row: usize) -> anyhow::Result<()> {
        let Some(menu) = &self.menu else {
            return Ok(());
        };
        let Some(action) = menu.entries[row].action.clone() else {
            return Ok(());
        };
        let setup = menu.listing.setup();
        self.close_menu()?;
        match action {
            Action::OpenEditor => self.open(Program::Editor),
            action @ Action::SetPaused(_) => {
                self.spawn(move |session| {
                    Done::Performed(super::perform(session, &action, setup.as_ref()))
                });
                Ok(())
            }
            action @ Action::Apply(_) => {
                if !self.busy() {
                    self.applying = Some(self.spawn(move |session| {
                        Done::Performed(super::perform(session, &action, setup.as_ref()))
                    }));
                }
                Ok(())
            }
        }
    }

    fn open(&mut self, program: Program) -> anyhow::Result<()> {
        if let Err(error) = self.programs.open(program) {
            eprintln!("crabrandr-gui: {error}");
            self.tell(vec![error])?;
        }
        Ok(())
    }
}
