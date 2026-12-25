use godot::prelude::*;
use godot::classes::{AudioStreamGeneratorPlayback};
use godot::classes::{Image,ImageTexture,Texture2D};
use godot::classes::image::Format;
use crate::common::system::{System,DisplayInfo};
use crate::common::gd_sys_display::SystemDisplayInfo;
use crate::common::rotate::rotate_rgba;
use crate::common::system::Rotation;
use crate::gameboy::gb_system::GbSystem;
use crate::gameboy::gb_link_system::GbLinkPair;
use crate::gameboy::gb_netlink::NetLink;
//use std::sync::atomic::Ordering;
use std::collections::VecDeque;
use std::collections::HashMap;
use crate::common::system_factory::{ CartSystem, load_system, LoadRequest };

#[derive(GodotClass)]
#[class(base=RefCounted)]
pub struct EmuSystem {
    system: Option<Box<dyn System>>,
    base: Base<RefCounted>,
    sys_display: Gd<SystemDisplayInfo>,
    playback: Option<Gd<AudioStreamGeneratorPlayback>>,
    cached_image: Option<Gd<Image>>,
    cached_texture: Option<Gd<ImageTexture>>,
    last_sample: Vector2,
    audio_fifo: VecDeque<f32>,
    /// the output buffer's size in frames (the most free space seen)
    audio_cap: i32,
    /// waiting for a cushion of sound before pushing again (after the buffer ran dry)
    audio_priming: bool,
    /// flicker blend (set_option "frame_blend": 0 off, 1 blend, 2 phosphor)
    blend: crate::common::frame_blend::FrameBlend,
    /// debugging: video / sound capture, input record / playback (common::capture)
    capture: Option<crate::common::capture::Capture>,
    /// the last frame's picture for `FramePipe` (filled at the end of run_slice)
    pipe: std::sync::Arc<std::sync::Mutex<PipeFrame>>,
}

/// A finished frame's picture (rotated, flicker-blended), RGBA8
#[derive(Default)]
pub struct PipeFrame {
    pixels: Vec<u8>,
    w: usize,
    h: usize,
    /// not shown yet
    fresh: bool,
}

impl PipeFrame {
    fn put(&mut self, px: &[u8], w: usize, h: usize) {
        self.pixels.clear();
        self.pixels.extend_from_slice(px);
        (self.w, self.h, self.fresh) = (w, h, true);
    }
    /// The picture if not taken yet (then it's taken)
    fn take(&mut self) -> Option<(&[u8], usize, usize)> {
        if !self.fresh || self.w == 0 || self.h == 0 { return None; }
        self.fresh = false;
        Some((&self.pixels, self.w, self.h))
    }
}

#[cfg(test)]
mod pipe_tests {
    use super::PipeFrame;
    #[test]
    fn a_frame_is_taken_once_and_replaced_whole() {
        let mut f = PipeFrame::default();
        assert!(f.take().is_none());
        f.put(&[1; 16], 2, 2);
        assert_eq!(f.take().map(|(p, w, h)| (p.to_vec(), w, h)), Some((vec![1; 16], 2, 2)));
        assert!(f.take().is_none(), "the same frame again");
        f.put(&[7; 8], 2, 1);
        assert_eq!(f.take().map(|(p, w, h)| (p.to_vec(), w, h)), Some((vec![7; 8], 2, 1)));
    }
}

/// `MIMESYS_FRAME_PIPE=0`: no frame pipe (the picture through EmuSystem.get_frame_texture,
/// which waits for the emulation thread's EmuSystem lock; before PS2 0499)
fn frame_pipe_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("MIMESYS_FRAME_PIPE").map_or(true, |v| v != "0"))
}

/// The picture for the main thread without the EmuSystem lock: the emulation thread
/// publishes each frame at the end of run_slice, and the main thread turns it into a
/// texture whenever it likes, while the next frame runs
#[derive(GodotClass)]
#[class(base=RefCounted, no_init)]
pub struct FramePipe {
    shared: std::sync::Arc<std::sync::Mutex<PipeFrame>>,
    image: Option<Gd<Image>>,
    texture: Option<Gd<ImageTexture>>,
}

#[godot_api]
impl FramePipe {
    /// The newest frame's texture (the same texture again when there's no new frame;
    /// null before the first)
    #[func]
    fn get_frame_texture(&mut self) -> Option<Gd<Texture2D>> {
        let fresh = {
            let mut f = self.shared.lock().unwrap();
            f.take().map(|(p, w, h)| (PackedByteArray::from(p), w as i32, h as i32))
        };
        if let Some((data, w, h)) = fresh {
            let same = self.image.as_ref().is_some_and(|i| i.get_width() == w && i.get_height() == h);
            if same {
                let img = self.image.as_mut().unwrap();
                img.set_data(w, h, false, Format::RGBA8, &data);
                let img = img.clone();
                self.texture.as_mut().unwrap().update(&img);
            } else {
                let img = Image::create_from_data(w, h, false, Format::RGBA8, &data).unwrap();
                self.texture = ImageTexture::create_from_image(&img);
                self.image = Some(img);
            }
        }
        self.texture.as_ref().map(|t| t.clone().upcast())
    }
}

#[godot_api]
impl IRefCounted for EmuSystem {
    fn init(base: Base<RefCounted>) -> Self {
        EmuSystem { system: None, base, playback: None,
             sys_display: Gd::from_object(SystemDisplayInfo::new_gameboy()),
             cached_image: None, cached_texture: None, last_sample: Vector2::ZERO,
             audio_fifo: VecDeque::new(), audio_cap: 0, audio_priming: true, blend: Default::default(), capture: None,
             pipe: Default::default(),
        }
    }
}

#[godot_api]
impl EmuSystem {
    #[func]
    fn load_cartridge(&mut self, system_id: GString, rom: PackedByteArray, filename: String, bios: PackedByteArray) -> bool {
        let system = match CartSystem::from_id(&system_id.to_string()) {
            Ok(s) => s,
            Err(e) => { godot_error!("{e}"); return false; }
        };
        let bios = if bios.is_empty() { None } else { Some(bios.to_vec()) };
        self.finish_load(LoadRequest::Cartridge { system, rom: rom.to_vec(), filename, bios })
    }

    #[func]
    fn load_arcade(&mut self, driver: GString, set_name: GString, regions: VarDictionary) -> bool {
        let mut map = HashMap::new();
        for (k, v) in regions.iter_shared() {
            let name: GString = k.to();
            let bytes: PackedByteArray = v.to();
            map.insert(name.to_string(), bytes.to_vec());
        }
        self.finish_load(LoadRequest::Arcade {
            driver: driver.to_string(),
            set_name: set_name.to_string(),
            regions: map,
        })
    }
 
    /// ROM loader helper (rom_loader.gd): `src` placed into `dst` like a MAME ROM_LOAD macro,
    /// see arcade::place_rom. Returns the new region.
    #[func]
    fn place_rom(dst: PackedByteArray, offset: i64, src: PackedByteArray, step: i64, group: i64, swap: bool) -> PackedByteArray {
        let mut d = dst.to_vec();
        crate::arcade::place_rom(&mut d, offset.max(0) as usize, src.as_slice(), step.max(1) as usize, group.max(1) as usize, swap);
        PackedByteArray::from(d.as_slice())
    }

    fn finish_load(&mut self, req: LoadRequest) -> bool {
        match load_system(req) {
            Ok(sys) => {
                self.capture = None;
                self.capture = crate::common::capture::Capture::from_env(sys.frame_time_usec(), sys.sample_rate());
                self.system = Some(sys);
                true
            }
            Err(e) => { godot_error!("load failed: {e}"); false }
        }
    }

    // TODO: call this run_slice or run_frame?
    /// The picture without this object's lock (see FramePipe); null with
    /// MIMESYS_FRAME_PIPE=0
    #[func]
    fn frame_pipe(&self) -> Option<Gd<FramePipe>> {
        frame_pipe_on().then(|| Gd::from_object(FramePipe { shared: self.pipe.clone(), image: None, texture: None }))
    }

    #[func]
    pub fn run_slice(&mut self, input: u32) {
        self.run_slice_inner(input);
        if frame_pipe_on() { self.publish_frame(); }
    }

    /// The frame just run into the pipe: rotated, flicker-blended, one copy
    fn publish_frame(&mut self) {
        let Some(sys) = &self.system else { return };
        let info = sys.display_info();
        let (w, h) = (info.buffer_width as usize, info.buffer_height as usize);
        let fb = sys.framebuffer();
        if fb.len() < w * h * 4 || w == 0 || h == 0 { return; }
        let rotated;
        let (src, w, h) = if matches!(info.rotation, Rotation::None) { (&fb[..w * h * 4], w, h) } else {
            rotated = rotate_rgba(fb, w, h, info.rotation);
            (&rotated.0[..], rotated.1, rotated.2)
        };
        let px = self.blend.apply(src);
        self.pipe.lock().unwrap().put(px, w, h);
    }

    fn run_slice_inner(&mut self, input: u32) {
        let Some(sys) = &mut self.system else { return };
        let Some(c) = &mut self.capture else {
            sys.run_frame(input);
            return;
        };
        // (capturing / recording / playing back input: the frame's input from there, and
        // its picture and sound to it)
        c.live.buttons = input;
        let i = c.input();
        sys.set_extra_input(i.ext);
        for (p, a) in i.analog.iter().enumerate() { sys.set_analog(p, *a); }
        sys.set_pointer(i.pointer.0, i.pointer.1, i.pointer.2);
        sys.run_frame(i.buttons);
        if c.capturing() {
            let audio = sys.drain_audio();
            let info = sys.display_info();
            let (pixels, w, h) = rotate_rgba(sys.framebuffer(), info.buffer_width as usize, info.buffer_height as usize, info.rotation);
            c.frame(&pixels, w, h, &audio);
            self.audio_fifo.extend(audio);
        } else {
            c.frame(&[], 0, 0, &[]);
        }
    }

    /// Extra input for the next run_slice: player 2 buttons 4-6 and players 3 / 4
    /// (common::input EXT_*).
    #[func]
    pub fn set_extra_input(&mut self, ext: u32) {
        if let Some(c) = &mut self.capture { c.live.ext = ext; }
        if let Some(sys) = &mut self.system { sys.set_extra_input(ext); }
    }

    /// Microseconds per frame for the loaded game (0 = the frontend's default).
    #[func]
    fn frame_time_usec(&self) -> i64 {
        self.system.as_ref().map(|s| s.frame_time_usec()).unwrap_or(0)
    }

    #[func]
    fn display_info(&self) -> Gd<SystemDisplayInfo> {
        let Some(sys)= &self.system else {
            return SystemDisplayInfo::from_core(DisplayInfo::default());
        };
        let mut info = sys.display_info();
        if !matches!(info.rotation, Rotation::None) {
            std::mem::swap(&mut info.buffer_width, &mut info.buffer_height);
            std::mem::swap(&mut info.visible_x, &mut info.visible_y);
            std::mem::swap(&mut info.visible_width, &mut info.visible_height);
        }
        SystemDisplayInfo::from_core(info)
    }

    fn state_path(sys: &dyn System, slot: u8) -> String {
        format!("{}/{}_slot{}.state", sys.save_state_path(), sys.save_filename(), slot)
    }

    /// Where `slot`'s state file lives ("" if nothing is loaded). May not exist yet.
    #[func]
    pub fn state_file_path(&self, slot: u8) -> GString {
        match &self.system {
            Some(sys) => GString::from(Self::state_path(sys.as_ref(), slot).as_str()),
            None => GString::new(),
        }
    }

    #[func]
    pub fn save_state_to_file(&mut self, slot: u8) -> bool {
        let Some(sys) = &mut self.system else { return false; };
        sys.prepare_save_state();
        let state_bytes = sys.save_state();
        if state_bytes.is_empty() {
            godot_print!("Save states aren't supported for this system yet");
            return false;
        }
        if !godot::classes::DirAccess::dir_exists_absolute(sys.save_state_path()) {
            godot::classes::DirAccess::make_dir_recursive_absolute(sys.save_state_path());
        }
        let save_path = Self::state_path(sys.as_ref(), slot);
        match godot::classes::FileAccess::open(&save_path, godot::classes::file_access::ModeFlags::WRITE) {
            Some(mut file) => {
                file.store_buffer(&PackedByteArray::from(&state_bytes[..]));
                file.flush();
                godot_print!("Save state slot {} saved to {}", slot, save_path);
                true
            }
            None => {
                godot_print!("Error: Couldn't open file for save state at {}", save_path);
                false
            }
        }
    }

    #[func]
    pub fn load_state_from_file(&mut self, slot: u8) -> bool {
        let Some(sys) = &mut self.system else { return false; };
        let save_path = Self::state_path(sys.as_ref(), slot);
        let Some(mut file) = godot::classes::FileAccess::open(&save_path, godot::classes::file_access::ModeFlags::READ) else {
            godot_print!("No save state found at {}", save_path);
            return false;
        };
        let len = file.get_length() as i64;
        let state_bytes = file.get_buffer(len).to_vec();
        match sys.load_state(&state_bytes) {
            Ok(()) => true,
            Err(e) => {
                godot_print!("Couldn't load slot {}: {}", slot, e);
                false
            }
        }
    }

    #[func]
    pub fn reset(&mut self) {
        let Some(sys) = &mut self.system else { return; };
        sys.reset();
    }


    #[func]
    pub fn get_display_info(&self) -> Gd<SystemDisplayInfo> {
        self.sys_display.clone()
    }

    #[func]
    pub fn power_on(&mut self) {
        let Some(sys) = &mut self.system else { return; };
        load_battery(sys.as_mut());
        if let Some(partner) = sys.link_partner() {
            load_battery(partner);
        }
        sys.power_on();
        println!("System Power On");
    }

    #[func]
    pub fn power_off(&mut self) {
        self.capture = None;
        let Some(sys) = &mut self.system else { return; };
        sys.power_off();
        self.check_and_save_sram();
        println!("System Power Off: Battery backed SRAM saved to persistent disk space safely.");
    }

    #[func]
    pub fn set_audio_playback(&mut self, playback: Gd<AudioStreamGeneratorPlayback>) {
        self.playback = Some(playback);
    }

    #[func]
    pub fn check_and_save_sram(&mut self) {
        let Some(sys) = &mut self.system else {return;};
        save_battery(sys.as_mut());
        if let Some(partner) = sys.link_partner() {
            save_battery(partner);
        }
    }

    #[func]
    pub fn is_frame_ready(&self) -> bool {
        let Some(sys) = &self.system else { return false;};
//        sys.frame_published.load(Ordering::Acquire)
//        sys.is_frame_ready()
        true
    }

    #[func]
    pub fn get_current_frame(&self) -> i64 {
        let Some(sys) = &self.system else { return 0;};
        sys.get_current_frame()
    }

    #[func]
    pub fn request_rewind_to_frame(&mut self, target_frame: i64) -> bool {
        false
    }

    #[func]
    pub fn get_oldest_rewindable_frame(&self) -> i64 {
        0
    }

    #[func]
    pub fn get_frame_texture(&mut self) -> Gd<Texture2D>  {
        let Some(sys) = &mut self.system else { return Default::default(); };
        //        sys.set_frame_published(false);
        //        sys.frame_published.store(false, Ordering::Release);
        let info = sys.display_info();
        let (pixels, w, h) = rotate_rgba(
            sys.framebuffer(),
            info.buffer_width as usize,
            info.buffer_height as usize,
            info.rotation,
        );
        let pixel_data = PackedByteArray::from(self.blend.apply(&pixels));
        //        let (w, h) = { let d = sys.display_info(); (d.visible_width, d.visible_height) };
//        let pixel_data = PackedByteArray::from(sys.framebuffer());
        let size_changed = self.cached_image.as_ref()
            .map_or(true, |img| img.get_width() != w as i32 || img.get_height() != h as i32);

        if self.cached_image.is_none() || size_changed {
            let image = Image::create_from_data(w as i32, h as i32, false, Format::RGBA8, &pixel_data).unwrap();
            let texture = ImageTexture::create_from_image(&image).unwrap();
            self.cached_image = Some(image);
            self.cached_texture = Some(texture);
        } else {
            if let Some(image) = self.cached_image.as_mut() {
                image.set_data(w as i32, h as i32, false, Format::RGBA8, &pixel_data);
            }
            let image_clone = self.cached_image.as_ref().unwrap().clone();
            if let Some(texture) = self.cached_texture.as_mut() {
                texture.update(&image_clone);
            }
        }
        self.cached_texture.as_ref().unwrap().clone().upcast()
    }

    #[func]
    pub fn update_audio_buffer(&mut self) {
        let Some(playback) = &mut self.playback else { return };

        let avail = playback.get_frames_available();
        // the buffer's size: the most free space seen; all of it free = it ran dry
        self.audio_cap = self.audio_cap.max(avail);
        if avail >= self.audio_cap - 16 && self.audio_cap > 0 {
            crate::common::debug_log::AUDIO_DRY.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.audio_priming = true;
        }
        if avail <= 0 { return; }

        if let Some(sys) = &mut self.system {
//            let apu = sys.bus.apu.get_mut();
//            self.audio_fifo.extend(apu.drain_samples());
            self.audio_fifo.extend(sys.drain_audio());
        } else { return; };
//        let raw_samples = apu.drain_samples(); // [L, R, L, R, ...]
//        let available_frames = raw_samples.len() / 2;

        let queued_frames = self.audio_fifo.len() / 2;
        // after running dry, build up 40 ms before playing again, so the next late frame
        // finds sound still queued instead of a gap
        if self.audio_priming {
            let rate = self.system.as_ref().map_or(44_100, |s| s.sample_rate()) as usize;
            if queued_frames < rate / 25 { return; }
            self.audio_priming = false;
        }
        let to_write = queued_frames.min(avail as usize);

        let mut frames = PackedVector2Array::new();
        frames.resize(to_write as usize);

//        let count = available_frames.min(avail as usize);

        for i in 0..to_write {
//            let left = raw_samples[i * 2];
//            let right = raw_samples[i * 2 + 1];
            let left = self.audio_fifo.pop_front().unwrap();
            let right = self.audio_fifo.pop_front().unwrap();
            let sample_vec = Vector2::new(left, right);
            frames[i] = sample_vec;
            self.last_sample = sample_vec;
        }
/*
        let target = 2048.0;
        let fill = (self.audio_fifo.len() / 2) as f32;
        let factor = (1.0 + 0.005 * (target - fill) / target).clamp(0.995, 1.005);
        if let Some(sys) = &mut self.system {
            sys.set_audio_rate_adjust(factor);
        } else { };
*/
        if to_write > 0 {
            playback.push_buffer(&frames);
        }

        // keep at least 0.1 s queued: a burst of frames after a slow one must not be thrown
        // away (heard as a skip)
        let rate = self.system.as_ref().map_or(44_100, |s| s.sample_rate()) as usize;
        let max_queued = ((avail as usize) * 4 * 2).max(rate / 10 * 2);
        while self.audio_fifo.len() > max_queued {
            self.audio_fifo.pop_front();
        }
        crate::common::debug_log::AUDIO_QUEUED.store(self.audio_fifo.len() as u64 / 2, std::sync::atomic::Ordering::Relaxed);
    }

    #[func]
    pub fn set_cheats(&mut self, codes: PackedStringArray) -> PackedStringArray {
        let codes: Vec<String> = codes.as_slice().iter().map(|s| s.to_string()).collect();
        let errors: Vec<String> = match self.system.as_mut().and_then(|s| s.set_cheat_codes(&codes)) {
            Some(errors) => errors,
            None => codes.iter().map(|_| "cheats aren't supported for this system yet".to_string()).collect(),
        };
        PackedStringArray::from_iter(errors.iter().map(|e| GString::from(e.as_str())))
    }

    #[func]
    pub fn supports_cheats(&mut self) -> bool {
        self.system.as_mut().map_or(false, |s| s.supports_cheats())
    }

    #[func]
    fn load_gb_link(&mut self, rom_a: PackedByteArray, name_a: String,
                    rom_b: PackedByteArray, name_b: String, bios: PackedByteArray) -> bool {
        let a = match GbSystem::from_rom(rom_a.as_slice(), &name_a, bios.as_slice()) {
            Ok(s) => s, Err(e) => { godot_error!("Game Boy 1: {e}"); return false; }
        };
        let b = match GbSystem::from_rom(rom_b.as_slice(), &name_b, bios.as_slice()) {
            Ok(s) => s, Err(e) => { godot_error!("Game Boy 2: {e}"); return false; }
        };
        self.system = Some(Box::new(GbLinkPair::new(a, b)));
        true
    }

    /// Two GBAs side by side, joined by a link cable (GBA 1 = multiplayer parent).
    #[func]
    fn load_gba_link(&mut self, rom_a: PackedByteArray, name_a: String,
                     rom_b: PackedByteArray, name_b: String, bios: PackedByteArray) -> bool {
        use crate::gba::{gba_link::GbaLinkPair, gba_system::GbaSystem};
        let a = match GbaSystem::from_rom(rom_a.as_slice(), &name_a, bios.as_slice()) {
            Ok(s) => s, Err(e) => { godot_error!("GBA 1: {e}"); return false; }
        };
        let b = match GbaSystem::from_rom(rom_b.as_slice(), &name_b, bios.as_slice()) {
            Ok(s) => s, Err(e) => { godot_error!("GBA 2: {e}"); return false; }
        };
        self.system = Some(Box::new(GbaLinkPair::new(a, b)));
        true
    }

    /// Debug reports also go to this file ("" = console only).
    #[func]
    fn set_debug_log(&mut self, path: GString) {
        crate::common::debug_log::set_path(&path.to_string());
    }

    /// The frontend's data folder as a real path (debug files land there when no log is open).
    #[func]
    fn set_data_dir(&mut self, path: GString) {
        crate::common::debug_log::set_data_dir(&path.to_string());
    }

    #[func]
    fn set_option(&mut self, key: GString, value: i64) {
        if key.to_string() == "frame_blend" { self.blend.set_mode(value as u8); return; }
        if let Some(sys) = &mut self.system {
            sys.set_option(&key.to_string(), value);
        }
    }

    /// The memory card in the slot (Dreamcast VMU) as card-file bytes (empty: no slot).
    #[func]
    fn get_memory_card(&self) -> PackedByteArray {
        match self.system.as_ref().and_then(|s| s.memory_card()) {
            Some(d) => PackedByteArray::from(&d[..]),
            None => PackedByteArray::new(),
        }
    }

    /// Put a card file in the slot (empty bytes: a new formatted card); `swap` pulls the old
    /// one out for a moment first.
    #[func]
    fn insert_memory_card(&mut self, data: PackedByteArray, swap: bool) -> bool {
        match &mut self.system { Some(s) => s.insert_memory_card(data.as_slice(), swap), None => false }
    }

    /// The game wrote to the card since the last call (then the card file needs saving).
    #[func]
    fn memory_card_dirty(&mut self) -> bool {
        match &mut self.system { Some(s) => s.memory_card_dirty(), None => false }
    }

    /// How many card slots the running system has (GameCube: 2, slots A and B; 0: none).
    #[func]
    fn memory_card_slots(&self) -> i64 {
        self.system.as_ref().map_or(0, |s| s.memory_card_slots() as i64)
    }

    /// Slot `slot`'s card as card-file bytes (empty: no card there).
    #[func]
    fn get_memory_card_in(&self, slot: i64) -> PackedByteArray {
        match self.system.as_ref().and_then(|s| s.memory_card_in(slot as usize)) {
            Some(d) => PackedByteArray::from(&d[..]),
            None => PackedByteArray::new(),
        }
    }

    /// Put a card file in slot `slot` (empty bytes: a new formatted card); `swap` pulls the
    /// old one out for a moment first.
    #[func]
    fn insert_memory_card_in(&mut self, slot: i64, data: PackedByteArray, swap: bool) -> bool {
        match &mut self.system { Some(s) => s.insert_memory_card_in(slot as usize, data.as_slice(), swap), None => false }
    }

    /// Take slot `slot`'s card out (false: that slot always has one).
    #[func]
    fn remove_memory_card_in(&mut self, slot: i64) -> bool {
        match &mut self.system { Some(s) => s.remove_memory_card_in(slot as usize), None => false }
    }

    /// The game wrote to slot `slot`'s card since the last call.
    #[func]
    fn memory_card_dirty_in(&mut self, slot: i64) -> bool {
        match &mut self.system { Some(s) => s.memory_card_dirty_in(slot as usize), None => false }
    }

    /// A Dreamcast card file: [free blocks, save names...] (empty: not a card image).
    #[func]
    fn memory_card_info(data: PackedByteArray) -> PackedStringArray {
        Self::card_info(GString::from("dc"), data)
    }

    /// A card file of `system` ("dc", "ps1"): [free blocks, save names...] (empty: not a
    /// card image).
    #[func]
    fn card_info(system: GString, data: PackedByteArray) -> PackedStringArray {
        let mut out = PackedStringArray::new();
        if system.to_string() == "ps2" {
            // PS2: [formatted / unformatted]
            for t in crate::ps2::memcard::summary(data.as_slice()).unwrap_or_default() { out.push(&GString::from(t.as_str())); }
            return out;
        }
        let summary = if system.to_string() == "gc" {
            crate::gamecube::memcard::summary(data.as_slice())
        } else if system.to_string() == "ps1" {
            crate::ps1::memcard::summary(data.as_slice())
        } else {
            crate::dreamcast::vmu::Vmu::summary(data.as_slice())
        };
        if let Some((free, files)) = summary {
            out.push(&GString::from(free.to_string().as_str()));
            for f in files { out.push(&GString::from(f.as_str())); }
        }
        out
    }

    /// Controller `port`'s analog sticks: left X / Y, right X / Y, 0-255 (128 centred)
    #[func]
    fn set_analog(&mut self, port: i64, lx: i64, ly: i64, rx: i64, ry: i64) {
        let c = |v: i64| v.clamp(0, 255) as u8;
        let a = [c(lx), c(ly), c(rx), c(ry)];
        if let Some(cap) = &mut self.capture { if let Some(p) = cap.live.analog.get_mut(port as usize) { *p = a; } }
        if let Some(sys) = &mut self.system { sys.set_analog(port as usize, a); }
    }

    /// Controller `port`'s rumble: (small motor, large motor), 0-255 each
    #[func]
    fn get_rumble(&self, port: i64) -> Vector2i {
        let (s, l) = self.system.as_ref().map_or((0, 0), |sys| sys.rumble(port as usize));
        Vector2i::new(s as i32, l as i32)
    }

    /// Light gun pointer (framebuffer pixels, -1 = off screen; buttons bit 0 left, bit 1 right)
    #[func]
    fn set_pointer(&mut self, x: i64, y: i64, buttons: i64) {
        if let Some(c) = &mut self.capture { c.live.pointer = (x as i32, y as i32, buttons as u32); }
        if let Some(sys) = &mut self.system {
            sys.set_pointer(x as i32, y as i32, buttons as u32);
        }
    }

    #[func]
    fn detect_rom(data: PackedByteArray, path: GString) -> PackedStringArray {
        use crate::common::rom_detect;
        let guesses = rom_detect::detect(data.as_slice(), &path.to_string());
        let mut lines = vec![if rom_detect::is_clear(&guesses) { "clear".to_string() } else { "ask".to_string() }];
        lines.extend(guesses.iter().map(|g| format!("{}|{}|{}", g.system, g.score, g.why)));
        PackedStringArray::from_iter(lines.iter().map(|s| GString::from(s.as_str())))
    }

    #[func]
    fn net_host(&mut self, port: i64) -> GString {
        let Some(sys) = &mut self.system else { return "Load a game first".into(); };
        match NetLink::host(port as u16) {
            Ok(link) => {
                if sys.attach_net(Some(link)) { GString::new() }
                else { "This system has no link port".into() }
            }
            Err(e) => GString::from(e.as_str()),
        }
    }

    #[func]
    fn net_join(&mut self, address: GString, port: i64) -> GString {
        let Some(sys) = &mut self.system else { return "Load a game first".into(); };
        match NetLink::join(&address.to_string(), port as u16) {
            Ok(link) => {
                if sys.attach_net(Some(link)) { GString::new() }
                else { "This system has no link port".into() }
            }
            Err(e) => GString::from(e.as_str()),
        }
    }

    #[func]
    fn net_disconnect(&mut self) {
        if let Some(sys) = &mut self.system {
            sys.attach_net(None);
        }
    }

    /// Debug log lines collected since the last call (GBA link log when "link_trace" is on).
    #[func]
    fn take_trace(&mut self) -> PackedStringArray {
        match &mut self.system {
            Some(sys) => PackedStringArray::from_iter(sys.take_trace().iter().map(|l| GString::from(l.as_str()))),
            None => PackedStringArray::new(),
        }
    }

    #[func]
    fn net_status(&self) -> GString {
        match &self.system {
            Some(sys) => GString::from(sys.cable_status().as_str()),
            None => GString::new(),
        }
    }
}

fn load_battery(sys: &mut dyn System) {
    let save_path = format!("{}/{}.sav", sys.save_battery_path(), sys.save_filename());
    if sys.has_battery() && godot::classes::FileAccess::file_exists(&save_path) {
        if let Some(mut file) = godot::classes::FileAccess::open(&save_path, godot::classes::file_access::ModeFlags::READ) {
            let len = file.get_length() as i64;
            let buffer = file.get_buffer(len);
            sys.load_sram(buffer.as_slice());
            godot_print!("SRAM loaded from {save_path}");
        }
    }
}

fn save_battery(sys: &mut dyn System) {
    if !sys.is_sram_dirty() {
        return;
    }
    let Some(sram) = sys.get_sram() else { return; };
    let sram = sram.to_vec();
    let dir = sys.save_battery_path().to_string();
    if !godot::classes::DirAccess::dir_exists_absolute(&dir) {
        godot::classes::DirAccess::make_dir_recursive_absolute(&dir);
    }
    let save_path = format!("{}/{}.sav", dir, sys.save_filename());
    if let Some(mut file) = godot::classes::FileAccess::open(&save_path, godot::classes::file_access::ModeFlags::WRITE) {
        file.store_buffer(&PackedByteArray::from(&sram[..]));
        file.flush();
        sys.clear_sram_dirty();
        godot_print!("SRAM saved to {save_path}");
    } else {
        godot_print!("Couldn't open {save_path} for saving");
    }
}