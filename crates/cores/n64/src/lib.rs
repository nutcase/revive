//! Thread-confined host for the bundled Mupen64Plus-Next software core.
use sha2::{Digest, Sha256};
use std::{
    cell::{Cell, OnceCell},
    ffi::{c_char, c_void, CString},
    marker::PhantomData,
    path::Path,
    rc::Rc,
    sync::{Mutex, MutexGuard},
};

static INSTANCE: Mutex<()> = Mutex::new(());
const LEGACY_MAGIC: &[u8; 8] = b"RVN64S01";
const STATE_MAGIC: &[u8; 8] = b"RVN64S02";
// Keep in sync with the software framebuffer bounds in bridge.c.
const MAX_WIDTH: usize = 1024;
const MAX_HEIGHT: usize = 625;
const FRAME_HEADER: usize = 8;
pub const RDRAM_BYTES: usize = 8 * 1024 * 1024;
// Two coverage/depth bits per 16-bit word of 8 MiB RDRAM.
const HIDDEN_BYTES: usize = 1024 * 1024;
const STATE_HEADER: usize = 72;

macro_rules! api {
    ($($field:ident: $ty:ty ; $symbol:literal),* $(,)?) => {
        struct Api { $($field: $ty,)* }
        impl Api {
            unsafe fn load(lib: &libloading::Library) -> Result<Self, String> {
                Ok(Self { $($field: *lib.get::<$ty>(concat!($symbol, "\0").as_bytes()).map_err(|e| e.to_string())?,)* })
            }
        }
    }
}
api! {
    load: unsafe extern "C" fn(*const u8, usize, *const c_char) -> bool ; "revive_n64_load",
    close: unsafe extern "C" fn() ; "revive_n64_close",
    step: unsafe extern "C" fn() -> bool ; "revive_n64_step",
    pixels: unsafe extern "C" fn() -> *const u8 ; "revive_n64_pixels",
    pack: unsafe extern "C" fn(*mut u8) ; "revive_n64_pack",
    unpack: unsafe extern "C" fn(*const u8) ; "revive_n64_unpack",
    restore_frame: unsafe extern "C" fn(*const u8, u32, u32) -> bool ; "revive_n64_restore_frame",
    width: unsafe extern "C" fn() -> u32 ; "revive_n64_width",
    height: unsafe extern "C" fn() -> u32 ; "revive_n64_height",
    audio: unsafe extern "C" fn() -> *const i16 ; "revive_n64_audio",
    audio_len: unsafe extern "C" fn() -> usize ; "revive_n64_audio_len",
    clear_audio: unsafe extern "C" fn() ; "revive_n64_clear_audio",
    audio_enabled: unsafe extern "C" fn(bool) ; "revive_n64_audio_enabled",
    button: unsafe extern "C" fn(u32, u32, bool) ; "revive_n64_button",
    axis: unsafe extern "C" fn(u32, i16, i16) ; "revive_n64_axis",
    fps: unsafe extern "C" fn() -> f64 ; "revive_n64_fps",
    memory: unsafe extern "C" fn(u32) -> *mut c_void ; "retro_get_memory_data",
    memory_size: unsafe extern "C" fn(u32) -> usize ; "retro_get_memory_size",
    state_size: unsafe extern "C" fn() -> usize ; "retro_serialize_size",
    serialize: unsafe extern "C" fn(*mut c_void, usize) -> bool ; "retro_serialize",
    unserialize: unsafe extern "C" fn(*const c_void, usize) -> bool ; "retro_unserialize",
}

pub struct Emulator {
    api: Api,
    // Drop unloads the core first, then the image, then its temporary directory.
    _library: libloading::Library,
    _directory: tempfile::TempDir,
    _lock: MutexGuard<'static, ()>,
    _thread: PhantomData<Rc<()>>,
    rom_hash: [u8; 32],
    ram: OnceCell<Vec<u8>>,
    spare_ram: Cell<Vec<u8>>,
    started: bool,
}

/// Normalize cartridge dumps to big-endian (.z64) independently of their name.
/// Bounds and alignment are checked before passing any data to native code.
pub fn normalize_rom(mut bytes: Vec<u8>) -> Result<Vec<u8>, String> {
    if !(0x1000..=64 * 1024 * 1024).contains(&bytes.len()) || !bytes.len().is_multiple_of(4) {
        return Err("N64 ROM must be 4 KiB–64 MiB and a multiple of four bytes".into());
    }
    match &bytes[..4] {
        [0x80, 0x37, 0x12, 0x40] => {}
        [0x37, 0x80, 0x40, 0x12] => {
            for pair in bytes.as_chunks_mut::<2>().0.iter_mut() {
                pair.swap(0, 1);
            }
        }
        [0x40, 0x12, 0x37, 0x80] => {
            for word in bytes.as_chunks_mut::<4>().0.iter_mut() {
                word.reverse();
            }
        }
        _ => return Err("Invalid N64 cartridge header".into()),
    }
    Ok(bytes)
}

/// A validated cartridge, ready for save-path selection before native startup.
pub struct Cartridge {
    bytes: Vec<u8>,
    hash: sha2::digest::Output<Sha256>,
}

impl Cartridge {
    pub fn new(bytes: Vec<u8>) -> Result<Self, String> {
        let bytes = normalize_rom(bytes)?;
        let hash = Sha256::digest(&bytes);
        Ok(Self { bytes, hash })
    }

    pub fn id(&self) -> String {
        format!("{:x}", self.hash)
    }
}

impl Emulator {
    pub fn load(rom: Vec<u8>, save_directory: &Path) -> Result<Self, String> {
        Self::load_cartridge(Cartridge::new(rom)?, save_directory)
    }

    pub fn load_cartridge(cartridge: Cartridge, save_directory: &Path) -> Result<Self, String> {
        let rom = cartridge.bytes;
        let lock = INSTANCE
            .try_lock()
            .map_err(|_| "An N64 core is already active")?;
        std::fs::create_dir_all(save_directory).map_err(|e| e.to_string())?;
        let directory = tempfile::tempdir().map_err(|e| e.to_string())?;
        let library_path = directory.path().join(if cfg!(target_os = "macos") {
            "core.dylib"
        } else if cfg!(target_os = "windows") {
            "core.dll"
        } else {
            "core.so"
        });
        std::fs::write(&library_path, include_bytes!(env!("REVIVE_N64_LIBRARY")))
            .map_err(|e| e.to_string())?;
        let save_dir = std::fs::canonicalize(save_directory).map_err(|e| e.to_string())?;
        let save_dir = CString::new(
            save_dir
                .to_str()
                .ok_or("N64 save directory must be UTF-8")?,
        )
        .map_err(|e| e.to_string())?;
        // Only our build-time embedded image is loaded, with local symbol scope.
        let library =
            unsafe { libloading::Library::new(&library_path) }.map_err(|e| e.to_string())?;
        let api = unsafe { Api::load(&library)? };
        if !unsafe { (api.load)(rom.as_ptr(), rom.len(), save_dir.as_ptr()) } {
            return Err("N64 could not load the cartridge".into());
        }
        Ok(Self {
            api,
            _library: library,
            _directory: directory,
            _lock: lock,
            _thread: PhantomData,
            rom_hash: cartridge.hash.into(),
            ram: OnceCell::new(),
            spare_ram: Cell::default(),
            started: false,
        })
    }
    pub fn step_frame(&mut self) -> Result<(), String> {
        self.invalidate_ram();
        if !unsafe { (self.api.step)() } {
            return Err("N64 requested shutdown".into());
        }
        self.started = true;
        Ok(())
    }
    pub fn frame(&self) -> (&[u8], usize, usize) {
        unsafe {
            let w = (self.api.width)() as usize;
            let h = (self.api.height)() as usize;
            (
                std::slice::from_raw_parts((self.api.pixels)(), w * h * 4),
                w,
                h,
            )
        }
    }
    pub fn frame_rate_hz(&self) -> f64 {
        unsafe { (self.api.fps)() }
    }
    pub fn set_audio_enabled(&mut self, enabled: bool) {
        unsafe { (self.api.audio_enabled)(enabled) };
    }
    pub fn drain_audio(&mut self, out: &mut Vec<i16>) {
        out.clear();
        unsafe {
            out.extend_from_slice(std::slice::from_raw_parts(
                (self.api.audio)(),
                (self.api.audio_len)(),
            ));
            (self.api.clear_audio)();
        }
    }
    pub fn set_button(&mut self, port: u32, id: u32, pressed: bool) {
        unsafe { (self.api.button)(port, id, pressed) };
    }
    /// SDL/libretro axis convention: negative Y points up; full range is i16.
    pub fn set_stick(&mut self, port: u32, x: i16, y: i16) {
        unsafe { (self.api.axis)(port, x, y) };
    }
    fn memory(&self, id: u32) -> &[u8] {
        unsafe {
            let ptr = (self.api.memory)(id).cast::<u8>();
            let len = (self.api.memory_size)(id);
            if ptr.is_null() || len == 0 {
                &[]
            } else {
                std::slice::from_raw_parts(ptr, len)
            }
        }
    }
    fn invalidate_ram(&mut self) {
        // Reuse the allocation across scans without copying RDRAM during play.
        if let Some(snapshot) = self.ram.take() {
            *self.spare_ram.get_mut() = snapshot;
        }
    }
    pub fn ram(&self) -> &[u8] {
        // Guest big-endian view. Only a memory reader needs a converted copy.
        self.ram.get_or_init(|| {
            let mut snapshot = self.spare_ram.take();
            snapshot.resize(RDRAM_BYTES, 0);
            let native = self.memory(2);
            let len = native.len().min(RDRAM_BYTES) & !3;
            for (dst, src) in snapshot[..len]
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(native[..len].as_chunks::<4>().0)
            {
                *dst = [src[3], src[2], src[1], src[0]];
            }
            snapshot[len..].fill(0);
            snapshot
        })
    }
    pub fn write_ram(&mut self, offset: usize, value: u8) -> bool {
        if offset >= RDRAM_BYTES {
            return false;
        }
        unsafe {
            let ptr = (self.api.memory)(2).cast::<u8>();
            if ptr.is_null() || (offset ^ 3) >= (self.api.memory_size)(2) {
                return false;
            }
            *ptr.add(offset ^ 3) = value;
        }
        if let Some(snapshot) = self.ram.get_mut() {
            snapshot[offset] = value;
        }
        true
    }
    pub fn persistent_save(&self) -> &[u8] {
        self.memory(0)
    }
    pub fn load_persistent_save(&mut self, data: &[u8]) -> Result<(), String> {
        if data.len() != self.memory(0).len() || data.is_empty() {
            return Err("Invalid N64 cartridge/Controller Pak save size".into());
        }
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), (self.api.memory)(0).cast(), data.len());
        }
        Ok(())
    }
    fn raw_state(&mut self) -> Result<Vec<u8>, String> {
        let mut data = vec![0; unsafe { (self.api.state_size)() }];
        self.invalidate_ram();
        if unsafe { (self.api.serialize)(data.as_mut_ptr().cast(), data.len()) } {
            Ok(data)
        } else {
            Err("N64 state save failed; run at least one frame first".into())
        }
    }
    /// Maximum on-disk size. Frames may change resolution between slots.
    pub fn max_state_size(&self) -> usize {
        STATE_HEADER
            + unsafe { (self.api.state_size)() }
            + HIDDEN_BYTES
            + FRAME_HEADER
            + MAX_WIDTH * MAX_HEIGHT * 4
    }
    pub fn save_state(&mut self) -> Result<Vec<u8>, String> {
        let raw = self.raw_state()?;
        let (rgba, width, height) = self.frame();
        let mut data =
            Vec::with_capacity(STATE_HEADER + raw.len() + HIDDEN_BYTES + FRAME_HEADER + rgba.len());
        data.extend_from_slice(STATE_MAGIC);
        data.extend_from_slice(&self.rom_hash);
        data.resize(STATE_HEADER, 0);
        data.extend_from_slice(&raw);
        let offset = data.len();
        data.resize(offset + HIDDEN_BYTES, 0);
        unsafe { (self.api.pack)(data[offset..].as_mut_ptr()) };
        data.extend_from_slice(&(width as u32).to_le_bytes());
        data.extend_from_slice(&(height as u32).to_le_bytes());
        data.extend_from_slice(rgba);
        let checksum = Sha256::digest(&data[STATE_HEADER..]);
        data[40..STATE_HEADER].copy_from_slice(&checksum);
        Ok(data)
    }
    pub fn load_state(&mut self, data: &[u8]) -> Result<(), String> {
        let size = unsafe { (self.api.state_size)() };
        let State { raw, frame, hidden } = validate_state(data, &self.rom_hash, size)?;
        // The native coroutine is initialized lazily. Only boot it after the
        // envelope is validated, before taking the rollback snapshot.
        if !self.started {
            self.step_frame()?;
            unsafe { (self.api.clear_audio)() };
        }
        let backup = self.raw_state()?;
        // Require precisely this core's native format/version and current ROM.
        if raw[..44] != backup[..44] {
            return Err("N64 state uses an incompatible native format".into());
        }
        if !unsafe { (self.api.unserialize)(raw.as_ptr().cast(), raw.len()) } {
            if !unsafe { (self.api.unserialize)(backup.as_ptr().cast(), backup.len()) } {
                return Err("N64 state recovery failed; restart the game".into());
            }
            return Err("N64 state load rejected; previous state restored".into());
        }
        if let Some(bits) = hidden {
            unsafe { (self.api.unpack)(bits.as_ptr()) };
        }
        // The host is paused here. Publish the saved image without stepping.
        let (ptr, w, h) = match frame {
            Some((pixels, width, height)) => (pixels.as_ptr(), width, height),
            None => (std::ptr::null(), 0, 0),
        };
        unsafe {
            (self.api.clear_audio)();
            if !(self.api.restore_frame)(ptr, w, h) {
                return Err("N64 framebuffer restore failed".into());
            }
        }
        Ok(())
    }
}
impl Drop for Emulator {
    fn drop(&mut self) {
        unsafe {
            (self.api.close)();
        }
    }
}

struct State<'a> {
    raw: &'a [u8],
    frame: Option<(&'a [u8], u32, u32)>,
    hidden: Option<&'a [u8]>,
}

fn validate_state<'a>(
    data: &'a [u8],
    rom_hash: &[u8; 32],
    size: usize,
) -> Result<State<'a>, String> {
    if size < 44 || data.len() < STATE_HEADER + size {
        return Err("Invalid N64 state size".into());
    }
    if &data[8..40] != rom_hash {
        return Err("N64 state belongs to a different ROM".into());
    }
    let payload = &data[STATE_HEADER..];
    let (raw, image) = payload.split_at(size);
    let mut hidden = None;
    let frame = match &data[..8] {
        magic if magic == LEGACY_MAGIC && image.is_empty() => None,
        magic if magic == STATE_MAGIC && image.len() >= HIDDEN_BYTES + FRAME_HEADER => {
            let (bits, image) = image.split_at(HIDDEN_BYTES);
            hidden = Some(bits);
            let width = u32::from_le_bytes(image[..4].try_into().unwrap());
            let height = u32::from_le_bytes(image[4..8].try_into().unwrap());
            let pixels = &image[FRAME_HEADER..];
            if !(1..=MAX_WIDTH).contains(&(width as usize))
                || !(1..=MAX_HEIGHT).contains(&(height as usize))
                || pixels.len() != width as usize * height as usize * 4
            {
                return Err("Invalid N64 state framebuffer".into());
            }
            Some((pixels, width, height))
        }
        _ => return Err("Invalid N64 state format".into()),
    };
    if Sha256::digest(payload)[..] != data[40..STATE_HEADER] {
        return Err("N64 state checksum mismatch".into());
    }
    Ok(State { raw, frame, hidden })
}

#[cfg(test)]
mod tests {
    use super::*;
    static LOCAL_TEST: Mutex<()> = Mutex::new(());
    #[test]
    fn parallel_video_and_vector_math_match_scalar_results() {
        run_native_test(b"revive_n64_test_video\0");
    }
    #[test]
    fn stereo_dma_preserves_guest_memory() {
        run_native_test(b"revive_n64_test_audio\0");
    }
    #[test]
    fn coroutine_preserves_host_floating_point_registers() {
        run_native_test(b"revive_n64_test_coroutine\0");
    }
    fn run_native_test(symbol: &[u8]) {
        let _lock = INSTANCE.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test-core");
        std::fs::write(&path, include_bytes!(env!("REVIVE_N64_LIBRARY"))).unwrap();
        unsafe {
            let lib = libloading::Library::new(path).unwrap();
            let test = lib.get::<unsafe extern "C" fn() -> bool>(symbol).unwrap();
            assert!(test());
        }
    }
    #[test]
    #[ignore = "requires a local cartridge via REVIVE_N64_TEST_ROM"]
    fn legacy_state_redraws_without_advancing_guest() {
        let _guard = LOCAL_TEST.lock().unwrap();
        let path = std::env::var_os("REVIVE_N64_TEST_ROM").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut core = Emulator::load(std::fs::read(path).unwrap(), dir.path()).unwrap();
        for _ in 0..600 {
            core.step_frame().unwrap();
        }
        assert!(core.ram.get().is_none());
        let saved_ram = core.ram().to_vec();
        let allocation = core.ram().as_ptr();
        let raw = core.raw_state().unwrap();
        let mut legacy = LEGACY_MAGIC.to_vec();
        legacy.extend_from_slice(&core.rom_hash);
        legacy.extend_from_slice(&Sha256::digest(&raw));
        legacy.extend_from_slice(&raw);
        for _ in 0..90 {
            core.step_frame().unwrap();
        }
        assert!(core.ram.get().is_none());
        assert_eq!(core.ram().as_ptr(), allocation);
        let later = core.frame().0.to_vec();
        core.load_state(&legacy).unwrap();
        assert!(core.ram() == saved_ram);
        let pixels = core.frame().0;
        assert!(pixels != later);
        assert!(pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[..3] != [0; 3]));
        core.step_frame().unwrap();
    }

    #[test]
    #[ignore = "requires a local cartridge via REVIVE_N64_TEST_ROM"]
    fn reopened_state_preserves_rendering_and_guest_ram() {
        let _guard = LOCAL_TEST.lock().unwrap();
        let path = std::env::var_os("REVIVE_N64_TEST_ROM").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let rom = std::fs::read(path).unwrap();
        let mut core = Emulator::load(rom.clone(), dir.path()).unwrap();
        for _ in 0..240 {
            core.step_frame().unwrap();
        }
        let state = core.save_state().unwrap();
        core.step_frame().unwrap();
        let expected = core.frame().0.to_vec();
        let ram = core.ram().to_vec();
        drop(core);
        let mut fresh = Emulator::load(rom, dir.path()).unwrap();
        fresh.load_state(&state).unwrap();
        fresh.step_frame().unwrap();
        assert!(fresh.ram() == ram);
        let pixels = fresh.frame().0;
        assert_eq!(pixels.len(), expected.len());
        let mismatches = pixels.iter().zip(&expected).filter(|(a, b)| a != b).count();
        assert_eq!(mismatches, 0);
    }

    #[test]
    fn normalizes_all_three_formats_and_rejects_invalid_roms() {
        let mut base = vec![0; 4096];
        base[..8].copy_from_slice(&[0x80, 0x37, 0x12, 0x40, 1, 2, 3, 4]);
        let mut v = base.clone();
        for w in v.as_chunks_mut::<2>().0.iter_mut() {
            w.reverse();
        }
        let mut n = base.clone();
        for w in n.as_chunks_mut::<4>().0.iter_mut() {
            w.reverse();
        }
        let id = Cartridge::new(base.clone()).unwrap().id();
        assert_eq!(id, Cartridge::new(v.clone()).unwrap().id());
        assert_eq!(id, Cartridge::new(n.clone()).unwrap().id());
        assert_eq!(normalize_rom(v).unwrap(), base);
        assert_eq!(normalize_rom(n).unwrap(), base);
        assert_eq!(normalize_rom(base.clone()).unwrap(), base);
        assert!(normalize_rom(vec![]).is_err());
        assert!(normalize_rom(vec![0; 4096]).is_err());
        base.push(0);
        assert!(normalize_rom(base).is_err());
    }
    #[test]
    fn validates_frame_dimensions_even_with_a_valid_checksum() {
        let hash = [7; 32];
        let mut data = vec![0; STATE_HEADER + 64 + HIDDEN_BYTES];
        data[..8].copy_from_slice(STATE_MAGIC);
        data[8..40].copy_from_slice(&hash);
        for (w, h) in [(0u32, 1u32), (1, 0), (2, 1), (u32::MAX, u32::MAX), (1, 1)] {
            data.truncate(STATE_HEADER + 64 + HIDDEN_BYTES);
            data.extend_from_slice(&w.to_le_bytes());
            data.extend_from_slice(&h.to_le_bytes());
            data.extend_from_slice(&[1, 2, 3, 255]);
            let checksum = Sha256::digest(&data[STATE_HEADER..]);
            data[40..STATE_HEADER].copy_from_slice(&checksum);
            assert_eq!(validate_state(&data, &hash, 64).is_ok(), (w, h) == (1, 1));
        }
    }

    #[test]
    fn rejects_truncated_foreign_and_corrupt_states() {
        let hash = [7; 32];
        let raw = vec![0; 64];
        let mut state = Vec::from(LEGACY_MAGIC.as_slice());
        state.extend_from_slice(&hash);
        state.extend_from_slice(&Sha256::digest(&raw));
        state.extend_from_slice(&raw);
        assert!(validate_state(&state, &hash, 64).is_ok());
        assert!(validate_state(&state, &[8; 32], 64).is_err());
        assert!(validate_state(&state[..20], &hash, 64).is_err());
        state[80] ^= 1;
        assert!(validate_state(&state, &hash, 64).is_err());
    }
}
