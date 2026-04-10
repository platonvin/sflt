use std::{
    collections::VecDeque,
    ffi::CString,
    fs::read_to_string,
    io::{Read, Write},
    ops::{Deref, DerefMut},
    panic::{self, PanicHookInfo},
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, Once, RwLock, RwLockReadGuard,
        atomic::{AtomicU32, Ordering},
        mpsc::sync_channel,
    },
    thread::{self, JoinHandle},
};

use sflt_common::{
    fx::{ChorusMode, ChorusUnit, ReverbMode, ReverbUnit},
    sfl2::hi::{EngineTweak, HostData},
    *,
};

use baseview::{Size, WindowHandle};
use fpsdk::{
    FromRawPtr, ProcessParamFlags, ValuePtr, create_plugin,
    host::{Buffer, GetName, Host, Message},
    plugin::{self, InfoBuilder, Plugin},
    voice::{
        self, LevelParams, OriginalLevelParams, Params, ReceiveVoiceHandler, SendVoiceHandler,
    },
};
use gui::{
    SfltChannelBack, SfltEngineMessage, SfltUiMessage, SfltUiState, WINDOW_HEIGHT, WINDOW_WIDTH,
};
use log::info;
use native_dialog::DialogBuilder;
use raw_window_handle::{HasRawWindowHandle, RawWindowHandle};
use ringbuf::{
    HeapRb,
    traits::{Consumer, Split},
};
use sfl2::{
    hi::{EnvPhase, RenderContext, SoundFont},
    lo::Gen,
};

#[cfg(target_os = "windows")]
use windows::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{GWLP_USERDATA, GetWindowLongPtrW},
};

use crate::{
    config::{CONFIG, RenameMode, save_config},
    gui::{HintText, MessageHandler},
};

const PARAM_LIST: &[SfltParam] = &[
    SfltParam::ReverbSend,
    SfltParam::ChorusSend,
    SfltParam::Modulation,
    SfltParam::Env2Attack,
    SfltParam::Env2Decay,
    SfltParam::Env2Sustain,
    SfltParam::Env2Release,
    SfltParam::Lfo2Delay,
    SfltParam::Lfo2Amount,
    SfltParam::Lfo2Speed,
    SfltParam::InitialFilterFc,
];

static ONCE: Once = Once::new();

static PREVIEW_OG_PARAMS: OriginalLevelParams = OriginalLevelParams {
    init_levels: LevelParams {
        pan: 0.0,
        vol: 1.0,
        pitch: 6000.0,
        mod_x: 1.0,
        mod_y: 1.0,
    },

    final_levels: LevelParams {
        pan: 0.0,
        vol: 0.707,
        pitch: 0.0,
        mod_x: 1.0,
        mod_y: 1.0,
    },
};

const PLUG_VERSION: u32 = 12;

#[derive(Debug)]
struct SfltFlVoiceData {
    tag: Option<voice::Tag>,
    params: voice::Params,
    last_vol: (f32, f32),
    channel: u8,
}

impl HostData for SfltFlVoiceData {}

type SfltVoiceFl = sfl2::hi::Voice<SfltFlVoiceData>;

struct Sflt {
    tag: plugin::Tag,
    editor_handle: Mutex<SfltUiLink>,
    ui_state: Arc<Mutex<SfltUiState<SfltMsgHandlerFl, Arc<SfltSharedState>>>>,

    common: Arc<Mutex<SfltCommon>>,
    audio: Mutex<SfltAudio>,
    host: Arc<RwLock<Host>>,
    state: Arc<SfltSharedState>,
}

type KeyNames = Box<[String; 132]>;

struct SfltCommon {
    lib_path_locator_queued: bool,
    soundfont_locator_queued: Option<Option<u8>>,
    key_name_locator_queued: Option<Option<u8>>,
    rename_queued: bool,
    load_handle: Option<JoinHandle<(Option<u8>, std::io::Result<Arc<SoundFont>>)>>,

    solo_key_names: Option<KeyNames>,
    multi_key_names: [Option<KeyNames>; 16],

    collect_files_buf: Vec<CString>,
    load_progress: Arc<AtomicU32>,
}

#[derive(Debug)]
struct SfltAudio {
    ctx: RenderContext,
    voices: VecDeque<SfltVoiceFl>,
    state: Arc<SfltSharedState>,

    // tmp buffers used for mixing
    v_buf: Vec<[f32; 2]>,
    iv_buf: Vec<f32>,
    env_buf: Vec<f32>,
    tmp_iv_buf: Vec<[f32; 2]>,

    sample_rate: u32,
    midi_port: i32,
    midi_channel: i32,

    preview_note: Option<SfltVoiceFl>,
    preview_preset: Option<usize>,

    polyphony: i32,

    reverb: Box<[ReverbUnit; 17]>,
    chorus: Box<[ChorusUnit; 17]>,
}

struct SfltUiLink {
    window_handle: Option<WindowHandle>,
    ui_msg: SfltChannelBack<Arc<SfltSharedState>>,
}

// translate linear velocity (0.0f..1.0f) to FL volume
fn velocity_to_fl_volume(velocity: f32) -> f32 {
    (10.0f32.powf(velocity * 1.333_471_1) - 1.0) / 10.0
}

fn inv_log_vol(value: f32, max_value: f32) -> f32 {
    (value + 1.0).ln() / (max_value + 1.0).ln()
}

fn volume_to_velocity(volume: f32) -> f32 {
    inv_log_vol(volume * 10.0, (261 * 10 / 127) as f32) // yes, really
}

fn translate_midi(value: i32, min: i32, max: i32) -> i32 {
    let value = value as f64;
    let range = (max - min) as f64;

    min + (value * range / 65535.0) as i32
}

struct SfltMsgHandlerFl {
    state: Arc<SfltSharedState>,
    host: Arc<RwLock<Host>>,
    tag: plugin::Tag,
}

impl MessageHandler for SfltMsgHandlerFl {
    fn handle_message(&mut self, msg: SfltUiMessage) -> Option<SfltUiMessage> {
        match msg {
            // hack for smoother UI: update value instantly before it goes over the channel
            SfltUiMessage::ParamChanged(param, value, channel) => {
                self.state.set_param(param, value, channel);

                if let Ok(mut host) = self.host.try_write() {
                    if channel.is_none() {
                        host.on_parameter(
                            self.tag,
                            param as usize,
                            ValuePtr::from_raw_ptr(value as isize),
                        );
                    }

                    host.on_hint(self.tag, get_param_value_text(param, value as i32));
                }

                Some(msg)
            }

            #[cfg(target_os = "windows")]
            SfltUiMessage::ParamMenuOpened(param, RawWindowHandle::Win32(hwnd)) => {
                // this sucks so much. i had to patch baseview in like 3 horrible ways just to get this working
                // fl studio seems to require sending this message inside wndproc, but it triggers a reentrant
                // window event which causes a double-borrow on the window's internal refcell. so i have to
                // submit a custom deferred task just to send this message outside the main wndproc loop
                let window_state = unsafe {
                    GetWindowLongPtrW(HWND(hwnd.hwnd), GWLP_USERDATA)
                        as *mut baseview::win::WindowState
                };

                if !window_state.is_null() {
                    let window_state = unsafe { &*window_state };

                    let host = self.host.clone();
                    let tag = self.tag;

                    window_state.deferred_tasks.borrow_mut().push_back(
                        baseview::win::WindowTask::User(Box::new(move || {
                            host.read().unwrap().on_message(
                                tag,
                                plugin::message::ShowStandardParamMenu(param as usize),
                            )
                        })),
                    );
                }

                None
            }

            #[cfg(target_os = "macos")]
            SfltUiMessage::ParamMenuOpened(param, RawWindowHandle::AppKit(handle)) => {
                let window_state = unsafe {
                    baseview::macos::WindowState::from_view(&*(handle.ns_view as *const _))
                };

                let host = self.host.clone();
                let tag = self.tag;

                window_state.trigger_deferrable_event(baseview::macos::WindowTask::User(Box::new(
                    move || {
                        host.read().unwrap().on_message(
                            tag,
                            plugin::message::ShowStandardParamMenu(param as usize),
                        );
                    },
                )));

                None
            }

            SfltUiMessage::HintChanged(hint) => {
                let Ok(mut host) = self.host.try_write() else {
                    return None;
                };

                match hint {
                    HintText::Hover(hint) => {
                        host.on_hint(self.tag, hint.into());
                    }

                    HintText::ParamHover(param, value) => {
                        host.on_hint(
                            self.tag,
                            format!(
                                "^b{}: {}",
                                PARAM_NAMES[param as usize],
                                get_param_value_text(param, value as i32)
                            ),
                        );
                    }

                    HintText::None => {
                        host.on_hint(self.tag, "".into());
                    }

                    _ => {}
                }

                None
            }

            _ => Some(msg),
        }
    }
}

impl Sflt {
    fn host(&self) -> RwLockReadGuard<'_, Host> {
        self.host.read().unwrap()
    }

    fn audio(&self) -> MutexGuard<'_, SfltAudio> {
        self.audio.lock().unwrap()
    }

    fn sf(&self, channel: Option<u8>) -> impl Deref<Target = Option<Arc<SoundFont>>> {
        self.state.soundfont(channel)
    }

    fn active_sf(&self, channel: Option<u8>) -> impl Deref<Target = Option<Arc<SoundFont>>> {
        if channel.is_some() {
            let sf = self.sf(channel);

            if sf.is_some() { sf } else { self.sf(None) }
        } else {
            self.sf(channel)
        }
    }

    fn active_preset(&self, channel: Option<u8>) -> Option<usize> {
        let bank = self.state.param(SfltParam::BankNumber, channel) as u8;
        let patch = self.state.param(SfltParam::PatchNumber, channel) as u8;

        self.active_sf(channel)
            .as_ref()?
            .get_preset_idx(bank, patch)
    }

    fn common(&self) -> MutexGuard<'_, SfltCommon> {
        self.common.lock().unwrap()
    }

    fn editor_handle(&self) -> MutexGuard<'_, SfltUiLink> {
        self.editor_handle.lock().unwrap()
    }

    fn is_soundfont_loaded(&self, channel: Option<u8>) -> bool {
        self.sf(channel).is_some()
    }

    fn update_name(&self) {
        if self.state.multi_timbral() {
            return;
        }

        let rename_mode = CONFIG.read().unwrap().rename_mode;
        let audio = self.audio();
        let Some(sf) = &*self.sf(None) else { return };

        let preset = self.active_preset(None);

        drop(audio);

        match rename_mode {
            RenameMode::None => {}

            RenameMode::SoundFont => self.host().on_message(
                self.tag,
                fpsdk::plugin::message::SetNewName(
                    sf.path.file_stem().unwrap().to_string_lossy().trim().into(),
                ),
            ),

            RenameMode::Preset => {
                if let Some(preset) = preset {
                    self.host().on_message(
                        self.tag,
                        fpsdk::plugin::message::SetNewName(sf.presets[preset].name.trim().into()),
                    )
                }
            }
        }
    }

    fn load_soundfont_threaded(&self, path: PathBuf, channel: Option<u8>) {
        let common = &mut *self.common();

        if common.load_handle.is_some() {
            common.load_handle = None;
        }

        self.unload_soundfont(channel);

        let load_progress = common.load_progress.clone();

        common.load_handle = Some(thread::spawn(move || {
            (
                channel,
                if let Some(sf) = try_fetch_soundfont(&path) {
                    Ok(sf)
                } else {
                    load_soundfont_into_db(path, load_progress)
                },
            )
        }));
    }

    fn load_soundfont_blocking(&self, path: PathBuf, channel: Option<u8>) -> std::io::Result<()> {
        self.unload_soundfont(channel);

        let sf = if let Some(sf) = try_fetch_soundfont(&path) {
            sf
        } else {
            load_soundfont_into_db(path, self.common().load_progress.clone())?
        };

        self.set_soundfont(Some(sf), channel);
        self.try_send_message(SfltEngineMessage::SoundFontLoadFinished(Ok(())));

        Ok(())
    }

    fn unload_soundfont(&self, channel: Option<u8>) {
        if !self.is_soundfont_loaded(channel) {
            return;
        }

        self.set_soundfont(None, channel);
    }

    fn set_soundfont(&self, sf: Option<Arc<SoundFont>>, channel: Option<u8>) {
        self.state.channel_state(channel).sf.store(sf);
    }

    fn clear_voices(&self) {
        let voice_handler = self.host().voice_handler();
        let mut voice_handler = voice_handler.lock().unwrap();

        for voice in &mut self.audio().voices {
            if let Some(tag) = voice.host_data.tag {
                voice_handler.kill(tag);
            }
        }
    }

    fn poll_ui_messages(&self) {
        let link = &mut *self.editor_handle();

        while let Some(msg) = link.ui_msg.0.try_pop() {
            self.apply_message(msg);
        }
    }

    fn apply_message(&self, msg: SfltUiMessage) {
        match msg {
            SfltUiMessage::EngineTweakChanged(tweak, enabled) => {
                let bit = 1u64 << tweak as usize;

                if enabled {
                    self.state.engine_tweaks.fetch_or(bit, Ordering::Relaxed);
                } else {
                    self.state.engine_tweaks.fetch_and(!bit, Ordering::Relaxed);
                }
            }

            SfltUiMessage::MultiTimbralChanged(multi) => {
                self.state.multi_timbral.store(multi, Ordering::Relaxed);
                self.host().on_message(
                    self.tag,
                    plugin::message::NamesChanged(GetName::Semitone(0, 0)),
                );
            }

            SfltUiMessage::FxTracksChanged(reverb, chorus, channel) => {
                self.state
                    .channel_state(channel)
                    .reverb_out
                    .store(reverb, Ordering::Relaxed);
                self.state
                    .channel_state(channel)
                    .chorus_out
                    .store(chorus, Ordering::Relaxed);
            }

            SfltUiMessage::MainOutChanged(send, channel) => {
                self.state
                    .channel_state(channel)
                    .main_out
                    .store(send, Ordering::Relaxed);
            }

            SfltUiMessage::FxChanged(reverb, chorus, channel) => {
                let audio = &mut *self.audio();

                audio
                    .state
                    .channel_state(channel)
                    .reverb
                    .store(reverb as i32, Ordering::Relaxed);
                audio
                    .state
                    .channel_state(channel)
                    .chorus
                    .store(chorus as i32, Ordering::Relaxed);
                audio.reverb[channel_idx(channel)].set_mode(reverb, audio.sample_rate);
                audio.chorus[channel_idx(channel)].set_mode(chorus, audio.sample_rate);
            }

            SfltUiMessage::ResamplingChanged(resampling, channel) => {
                self.state
                    .channel_state(channel)
                    .resampling
                    .store(resampling as i32, Ordering::Relaxed);
            }

            SfltUiMessage::FilterBypassChanged(bypass, channel) => {
                self.state
                    .channel_state(channel)
                    .filter_bypass
                    .store(bypass, Ordering::Relaxed);
            }

            SfltUiMessage::ParamChanged(
                param @ (SfltParam::BankNumber | SfltParam::PatchNumber),
                value,
                channel,
            ) if !self.state.multi_timbral() => {
                self.state.set_param(param, value, channel);
                self.common().rename_queued = true;
            }

            SfltUiMessage::ParamChanged(param, value, channel) => {
                self.state.set_param(param, value, channel);
            }

            SfltUiMessage::SoundFontChanged(path, channel) => {
                self.load_soundfont_threaded(path, channel);
            }

            SfltUiMessage::SoundFontCleared(channel) => {
                self.unload_soundfont(channel);
            }

            SfltUiMessage::LibraryPathLocator => {
                self.common().lib_path_locator_queued = true;
            }

            SfltUiMessage::SoundFontLocator(channel) => {
                self.common().soundfont_locator_queued = Some(channel);
            }

            SfltUiMessage::LoadKeyNames(path, channel) => {
                if let Ok(key_names) = read_to_string(path) {
                    self.load_key_names(key_names, channel);
                }
            }

            SfltUiMessage::LocateKeyNames(channel) => {
                self.common().key_name_locator_queued = Some(channel);
            }

            SfltUiMessage::ClearKeyNames(Some(channel)) => {
                self.common().multi_key_names[channel as usize] = None;
                self.host().on_message(
                    self.tag,
                    plugin::message::NamesChanged(GetName::Semitone(0, 0)),
                );
            }

            SfltUiMessage::ClearKeyNames(None) => {
                self.common().solo_key_names = None;
                self.host().on_message(
                    self.tag,
                    plugin::message::NamesChanged(GetName::Semitone(0, 0)),
                );
            }

            SfltUiMessage::SetPreviewNote(preset) => {
                let audio = &mut *self.audio();

                if preset != audio.preview_preset {
                    if let Some(preset) = preset {
                        let host_data = SfltFlVoiceData {
                            params: Params {
                                init_levels: PREVIEW_OG_PARAMS.init_levels.clone(),
                                final_levels: PREVIEW_OG_PARAMS.final_levels.clone(),
                                ptr: &PREVIEW_OG_PARAMS as *const _ as *mut _,
                            },
                            tag: None,
                            last_vol: (0.0, 0.0),
                            channel: 0,
                        };

                        audio.preview_note = Some(Self::spawn_voice(
                            &self.sf(None),
                            &mut audio.ctx,
                            host_data,
                            Some(preset),
                            60.0,
                            100,
                        ));
                    } else if let Some(v) = &mut audio.preview_note
                        && !v.released
                    {
                        let mut inst_voices = v.inst_voices.take().unwrap();

                        for iv in &mut inst_voices {
                            iv.release(&mut audio.ctx);
                        }

                        v.released = true;
                        v.inst_voices = Some(inst_voices);
                    }
                }

                audio.preview_preset = preset;
            }

            _ => {}
        }
    }

    fn spawn_voice(
        sf: &Option<Arc<SoundFont>>,
        ctx: &mut RenderContext,
        host_data: SfltFlVoiceData,
        preset_idx: Option<usize>,
        pitch: f32,
        vel: u8,
    ) -> SfltVoiceFl {
        if let (Some(sf), Some(preset)) = (sf, preset_idx) {
            sf.spawn_voice(host_data, preset, pitch, vel, ctx)
        } else {
            SoundFont::spawn_dummy_voice(host_data)
        }
    }

    fn is_window_open(&self) -> bool {
        self.editor_handle().window_handle.is_some()
    }

    fn try_send_message(&self, msg: SfltEngineMessage<Arc<SfltSharedState>>) {
        if self.is_window_open() {
            let _ = self.editor_handle().ui_msg.1.send(msg);
        }
    }
}

impl Plugin for Sflt {
    fn info(&self) -> plugin::Info {
        InfoBuilder::new_full_gen("SFLT", "SFLT", PARAM_NAMES.len() as u32)
            .cant_smart_disable()
            .want_new_tick()
            .can_send()
            .can_steal_kb_focus()
            .with_poly(32)
            .build()
    }

    fn new(host: Host, tag: plugin::Tag) -> Self
    where
        Self: Sized,
    {
        init();

        config::load_config().unwrap();

        info!("init plugin with tag {}", tag);

        let state = Arc::new(SfltSharedState::new());

        let ui_rb = HeapRb::new(32);
        let (ui_prod, ui_cons) = ui_rb.split();
        let (engine_prod, engine_cons) = sync_channel(32);

        let host = Arc::new(RwLock::new(host));
        let load_progress = Arc::new(AtomicU32::new(0));

        Sflt {
            tag,
            host: host.clone(),
            common: Arc::new(Mutex::new(SfltCommon {
                lib_path_locator_queued: false,
                soundfont_locator_queued: None,
                key_name_locator_queued: None,
                rename_queued: false,
                load_handle: None,
                solo_key_names: None,
                multi_key_names: [const { None }; 16],
                collect_files_buf: vec![],
                load_progress: load_progress.clone(),
            })),

            editor_handle: Mutex::new(SfltUiLink {
                window_handle: None,
                ui_msg: (ui_cons, engine_prod),
            }),
            ui_state: Arc::new(Mutex::new(SfltUiState::new(
                (ui_prod, engine_cons),
                state.clone(),
                SfltMsgHandlerFl {
                    state: state.clone(),
                    host,
                    tag,
                },
                load_progress,
            ))),

            state: state.clone(),

            audio: Mutex::new(SfltAudio {
                state: state.clone(),
                voices: VecDeque::new(),
                ctx: RenderContext::new(),
                v_buf: vec![],
                iv_buf: vec![],
                env_buf: vec![],
                tmp_iv_buf: vec![],

                sample_rate: 44100,
                midi_port: -1,
                midi_channel: 0,

                preview_note: None,
                preview_preset: None,

                polyphony: 32,

                reverb: Box::new([const { ReverbUnit::new() }; 17]),
                chorus: Box::new([const { ChorusUnit::new() }; 17]),
            }),
        }
    }

    fn name_of(&self, message: GetName) -> String {
        match message {
            GetName::Param(index) => PARAM_NAMES[index].into(),

            GetName::ParamValue(param, value) => {
                get_param_value_text(SfltParam::try_from(param as i32).unwrap(), value as i32)
            }

            GetName::Semitone(note, channel) => self.get_key_name(
                note,
                if self.state.multi_timbral() {
                    Some(channel)
                } else {
                    None
                },
            ),

            _ => "".into(),
        }
    }

    fn idle(&self) {
        let Ok(mut common) = self.common.try_lock() else {
            return;
        };

        if common.lib_path_locator_queued {
            common.lib_path_locator_queued = false;

            let lock = CONFIG.read().unwrap();
            let dialog = DialogBuilder::file()
                .set_location(&lock.library_path)
                .set_title("Select library path...")
                .open_single_dir();

            drop(lock);

            let result = dialog.show();

            if let Ok(Some(result)) = result {
                CONFIG.write().unwrap().library_path = result;
                let _ = save_config();
            }
        }

        if common.rename_queued {
            common.rename_queued = false;
            drop(common);

            self.update_name();

            common = self.common();
        }

        if let Some(channel) = common.key_name_locator_queued.take() {
            let lock = CONFIG.read().unwrap();
            let dialog = DialogBuilder::file()
                .set_location(&lock.library_path)
                .add_filter("Text files", [".txt"])
                .set_title("Select a text file...")
                .open_single_file();

            drop(lock);

            let result = dialog.show();

            if let Ok(Some(result)) = result
                && let Ok(key_names) = read_to_string(result)
            {
                drop(common);

                self.load_key_names(key_names, channel);

                common = self.common();
            }
        }

        if let Some(channel) = common.soundfont_locator_queued.take() {
            let path = CONFIG.read().unwrap().library_path.clone();
            let result = DialogBuilder::file()
                .set_location(&path)
                .add_filter("SoundFont files", [".sf2", ".sf3"])
                .set_title("Select a SoundFont file...")
                .open_single_file()
                .show();

            if let Ok(Some(result)) = result {
                drop(common);

                self.try_send_message(SfltEngineMessage::SoundFontLoadStarted);
                self.load_soundfont_threaded(result, channel);

                common = self.common();
            }
        }

        // check if threaded sf load finished
        if let Some(join_handle) = &mut common.load_handle
            && join_handle.is_finished()
        {
            let join_handle = common.load_handle.take().unwrap();

            drop(common);

            match join_handle.join() {
                Ok((channel, Ok(sf))) => {
                    self.set_soundfont(Some(sf.clone()), channel);
                    self.try_send_message(SfltEngineMessage::SoundFontLoadFinished(Ok(())));
                    self.update_preset(channel);

                    self.common().rename_queued = true;
                }

                Ok((_, Err(e))) => {
                    self.try_send_message(SfltEngineMessage::SoundFontLoadFinished(Err(
                        get_error_string(e),
                    )));
                }

                _ => {
                    self.try_send_message(SfltEngineMessage::SoundFontLoadFinished(Err(
                        "panicked while loading!",
                    )));
                }
            }
        }
    }

    fn process_event(&self, event: fpsdk::host::Event) {
        if let fpsdk::host::Event::MaxPoly(poly) = event {
            let audio = &mut *self.audio();

            audio.polyphony = poly;

            if poly != 0 && poly as usize > audio.voices.len() {
                audio.voices.reserve(poly as usize - audio.voices.len());
            }
        }
    }

    fn process_param(
        &self,
        index: usize,
        value: ValuePtr,
        flags: ProcessParamFlags,
    ) -> Box<dyn fpsdk::AsRawPtr> {
        let mut val = value.get();
        let param = SfltParam::try_from(index as i32).unwrap_or(SfltParam::Env2Attack);

        if flags.contains(ProcessParamFlags::FROM_MIDI) {
            let min = get_param_min_value(param);
            let max = get_param_max_value(param);
            val = translate_midi(val, min, max);
        }

        if flags.contains(ProcessParamFlags::GET_VALUE) {
            val = self.state.param(param, None) as i32
        }

        if flags.contains(ProcessParamFlags::UPDATE_VALUE) {
            self.state.set_param(param, val as f32, None);
        }

        Box::new(val)
    }

    fn on_message(&self, message: fpsdk::host::Message<'_>) -> isize {
        match message {
            Message::SetSampleRate(smplrate) => {
                self.audio().sample_rate = smplrate;
            }

            // only sent on GUI thread, i assume
            Message::SetFocus(focused) => {
                self.try_send_message(SfltEngineMessage::FlSetFocus(focused));
            }

            // `handle` is a native handle to the parent window to attach your child window to
            #[cfg(target_os = "windows")]
            Message::ShowEditor(Some(handle)) => {
                // older FL compatibility: if the window already exists, return it
                if let Some(existing) = &mut self.editor_handle().window_handle {
                    let RawWindowHandle::Win32(raw) = existing.raw_window_handle() else {
                        panic!()
                    };

                    return raw.hwnd as isize;
                }

                let mut raw_handle = raw_window_handle::Win32WindowHandle::empty();
                let scaling = CONFIG.read().unwrap().scale_factor as f64 / 100.0;
                let window_options = baseview::WindowOpenOptions {
                    title: "SFLT".into(),
                    size: Size::new(WINDOW_WIDTH as f64, WINDOW_HEIGHT as f64),
                    scale: baseview::WindowScalePolicy::ScaleFactor(scaling),
                    #[cfg(feature = "glow")]
                    gl_config: Some(Default::default()),
                };

                raw_handle.hwnd = handle.raw_handle();

                let child_window = gui::egui_window(
                    self.ui_state.clone(),
                    window_options,
                    RawWindowHandle::Win32(raw_handle),
                );
                let child_raw = child_window.raw_window_handle();

                self.editor_handle().window_handle = Some(child_window);
                self.try_send_message(SfltEngineMessage::WindowHandleCreated(child_raw));

                let RawWindowHandle::Win32(raw) = child_raw else {
                    panic!()
                };

                // return window handle so FL can position and resize the border accordingly
                return raw.hwnd as isize;
            }

            #[cfg(target_os = "macos")]
            Message::ShowEditor(Some(handle)) => {
                use raw_window_handle::AppKitWindowHandle;

                let window_options = baseview::WindowOpenOptions {
                    title: "SFLT".into(),
                    size: Size::new(WINDOW_WIDTH as f64, WINDOW_HEIGHT as f64),
                    scale: baseview::WindowScalePolicy::SystemScaleFactor,
                };

                let mut raw_handle = AppKitWindowHandle::empty();
                raw_handle.ns_view = handle.raw_handle();

                let child_window = gui::egui_window(
                    self.ui_state.clone(),
                    window_options,
                    RawWindowHandle::AppKit(raw_handle),
                );
                let child_raw = child_window.raw_window_handle();

                self.editor_handle().window_handle = Some(child_window);
                self.try_send_message(SfltEngineMessage::WindowHandleCreated(child_raw));

                let RawWindowHandle::AppKit(raw) = child_raw else {
                    panic!()
                };

                // return window handle so FL can position and resize the border accordingly
                return raw.ns_view as isize;
            }

            Message::ShowEditor(None) => {
                if let Some(handle) = &mut self.editor_handle().window_handle {
                    handle.close();
                }
                self.editor_handle().window_handle = None;
            }

            Message::Flush => {
                self.clear_voices();
            }

            Message::CollectFile(idx) => {
                let common = &mut *self.common();

                if idx == 0 {
                    common.collect_files_buf.clear();

                    if let Some(sf) = &*self.state.soundfont(None)
                        && let Ok(path) = CString::new(sf.path.to_string_lossy().into_owned())
                    {
                        common.collect_files_buf.push(path);
                    }

                    for i in 0..16 {
                        if let Some(sf) = &*self.state.soundfont(Some(i))
                            && let Ok(path) = CString::new(sf.path.to_string_lossy().into_owned())
                        {
                            common.collect_files_buf.push(path);
                        }
                    }
                }

                if let Some(path) = common.collect_files_buf.get(idx) {
                    return path.as_ptr() as isize;
                }
            }

            _ => {}
        }

        0
    }

    fn render(&self, _input: &[[f32; 2]], output: &mut [[f32; 2]]) {
        self.poll_ui_messages();

        let mut audio = self.audio();

        audio.render(output, &self.host(), self.tag);
    }

    fn save_state(&self, mut writer: plugin::StateWriter) {
        writer.write(&PLUG_VERSION.to_le_bytes()).unwrap();

        let data = self.serialize_state();

        writer
            .write_all(&(data.len() as u32).to_le_bytes())
            .unwrap();
        writer.write_all(&data).unwrap();
    }

    fn load_state(&self, mut reader: plugin::StateReader) {
        let mut buf_4 = [0u8; 4];

        reader.read_exact(&mut buf_4).unwrap();
        let version = u32::from_le_bytes(buf_4);

        if version >= 8 {
            reader.read_exact(&mut buf_4).unwrap();

            let blocksize = u32::from_le_bytes(buf_4) as usize;
            let mut data = vec![0u8; blocksize];

            reader.read_exact(&mut data).unwrap();

            let _ = self.deserialize_state(data.as_slice(), version);
        } else {
            self.load_legacy(&mut reader, version);
        }
    }

    fn voice_handler(&self) -> Option<&dyn ReceiveVoiceHandler> {
        self.poll_ui_messages();
        Some(self)
    }
}

impl Sflt {
    fn deserialize_state(&self, mut reader: impl Read, version: u32) -> std::io::Result<()> {
        self.deserialize_channel_state(None, &mut reader, version)?;

        for i in 0..16 {
            self.deserialize_channel_state(Some(i), &mut reader, version)?;
        }

        // global state
        let mut buf_1 = [0u8];

        reader.read_exact(&mut buf_1)?;

        self.state
            .multi_timbral
            .store(buf_1[0] != 0, Ordering::SeqCst);

        {
            let mut buf_8 = [0u8; 8];
            let mut tweak_count = 0;
            let mut loaded_tweaks = 0;

            if version >= 12 {
                reader.read_exact(&mut buf_1)?;
                reader.read_exact(&mut buf_8)?;
                tweak_count = buf_1[0];
                loaded_tweaks = u64::from_le_bytes(buf_8);
            }

            let mask = u64::MAX << tweak_count;
            let mut compat_mask = tweak_mask_compat() & mask;

            // pre-0.5 behaviour
            if version <= 6 {
                compat_mask |= 1 << EngineTweak::SkipShortEnvPhases as usize;
            }

            self.state
                .engine_tweaks
                .store((loaded_tweaks & !mask) | compat_mask, Ordering::SeqCst);
        }

        // find valid presets
        self.update_all_presets();

        Ok(())
    }

    fn serialize_state(&self) -> Vec<u8> {
        let mut output = vec![];

        self.serialize_channel_state(None, &mut output).unwrap();

        for i in 0..16 {
            self.serialize_channel_state(Some(i), &mut output).unwrap();
        }

        // global state
        output
            .write_all(&[self.state.multi_timbral() as u8])
            .unwrap();
        output
            .write_all(&[EngineTweak::EngineTweakMax as u8])
            .unwrap();
        output
            .write_all(
                &self
                    .state
                    .engine_tweaks
                    .load(Ordering::SeqCst)
                    .to_le_bytes(),
            )
            .unwrap();

        output
    }

    fn deserialize_channel_state(
        &self,
        channel: Option<u8>,
        reader: &mut impl Read,
        version: u32,
    ) -> std::io::Result<()> {
        let mut buf_4 = [0u8; 4];
        let mut buf_1 = [0u8];

        // read block size
        reader.read_exact(&mut buf_4)?;

        let blocksize = u32::from_le_bytes(buf_4) as usize;
        let mut block_data = vec![0u8; blocksize];

        // read block data
        reader.read_exact(&mut block_data)?;

        {
            let mut reader = block_data.as_slice();
            let state = self.state.channel_state(channel);

            for param in PARAM_LIST {
                reader.read_exact(&mut buf_4)?;

                let mut value = f32::from_le_bytes(buf_4);

                if version < 12 && value == 0.0 {
                    value = -1.0;
                }

                self.state.set_param(*param, value, channel);
            }

            // read filename

            reader.read_exact(&mut buf_4)?;

            let filename_size = u32::from_le_bytes(buf_4) as usize;
            let mut filename_bytes = vec![0; filename_size];
            reader.read_exact(&mut filename_bytes).unwrap();

            if let Some(0) = filename_bytes.last() {
                filename_bytes.pop();
            }

            let filename: PathBuf = String::from_utf8(filename_bytes).unwrap().into();

            reader.read_exact(&mut buf_1)?;
            self.state
                .set_param(SfltParam::BankNumber, buf_1[0] as f32, channel);
            reader.read_exact(&mut buf_1)?;
            self.state
                .set_param(SfltParam::PatchNumber, buf_1[0] as f32, channel);

            reader.read_exact(&mut buf_1)?;
            state.filter_bypass.store(buf_1[0] != 0, Ordering::SeqCst);

            reader.read_exact(&mut buf_4)?;
            state
                .resampling
                .store(i32::from_le_bytes(buf_4), Ordering::SeqCst);
            reader.read_exact(&mut buf_4)?;
            state
                .reverb_out
                .store(i32::from_le_bytes(buf_4), Ordering::SeqCst);
            reader.read_exact(&mut buf_4)?;
            state
                .chorus_out
                .store(i32::from_le_bytes(buf_4), Ordering::SeqCst);
            reader.read_exact(&mut buf_4)?;
            state
                .reverb
                .store(i32::from_le_bytes(buf_4), Ordering::SeqCst);
            reader.read_exact(&mut buf_4)?;
            state
                .chorus
                .store(i32::from_le_bytes(buf_4), Ordering::SeqCst);

            // load soundfont
            // first, try a direct load of the full path in the FLP
            let mut loaded_ok = self
                .load_soundfont_blocking(filename.clone(), channel)
                .is_ok();

            // if that fails, search for the filename in SFLT's library path
            if !loaded_ok && let Ok(path) = locate_soundfont(filename.clone()) {
                loaded_ok = self.load_soundfont_blocking(path, channel).is_ok();
            }

            // if that failed too, ask FL Studio to locate the file in its search directories
            if !loaded_ok {
                let located = self.host().on_message(
                    self.tag,
                    plugin::message::LocateDataFile(filename.to_string_lossy().into()),
                );

                if !located.is_empty() {
                    loaded_ok = self
                        .load_soundfont_blocking(located.into(), channel)
                        .is_ok();
                }
            }

            if loaded_ok {
                self.update_preset(channel);
            }

            if version >= 9 {
                // load key names
                reader.read_exact(&mut buf_4)?;

                let key_names_len = u32::from_le_bytes(buf_4) as usize;
                let mut key_names_buf = vec![0u8; key_names_len];

                reader.read_exact(key_names_buf.as_mut_slice())?;

                if let Ok(key_names) = key_names_buf.try_into() {
                    self.load_key_names(key_names, channel);
                }
            }

            if version >= 10 {
                reader.read_exact(&mut buf_4)?;
                state
                    .main_out
                    .store(i32::from_le_bytes(buf_4), Ordering::SeqCst);
            }

            if version >= 11 {
                reader.read_exact(&mut buf_4)?;
                state
                    .linkage
                    .data
                    .store(u32::from_le_bytes(buf_4), Ordering::SeqCst);
            }
        }

        Ok(())
    }

    fn serialize_channel_state(
        &self,
        channel: Option<u8>,
        vec: &mut Vec<u8>,
    ) -> std::io::Result<()> {
        let mut writer = vec![];
        let state = self.state.channel_state(channel);

        for param in PARAM_LIST {
            writer.write(&self.state.param(*param, channel).to_le_bytes())?;
        }

        if let Some(sf) = &*state.sf.load() {
            let path = sf.path.as_os_str().to_string_lossy();
            let len = path.len() as u32;

            writer.write(&len.to_le_bytes())?;
            writer.write(path.as_bytes())?;
        } else {
            // write length 0 and continue
            writer.write(&0u32.to_le_bytes())?;
        }

        writer.write(&(self.state.param(SfltParam::BankNumber, channel) as u8).to_le_bytes())?;
        writer.write(&(self.state.param(SfltParam::PatchNumber, channel) as u8).to_le_bytes())?;

        writer.write(
            &if self.state.primary.filter_bypass.load(Ordering::SeqCst) {
                [1u8]
            } else {
                [0u8]
            },
        )?;

        writer.write(&state.resampling.load(Ordering::SeqCst).to_le_bytes())?;
        writer.write(&state.reverb_out.load(Ordering::SeqCst).to_le_bytes())?;
        writer.write(&state.chorus_out.load(Ordering::SeqCst).to_le_bytes())?;
        writer.write(&state.reverb.load(Ordering::SeqCst).to_le_bytes())?;
        writer.write(&state.chorus.load(Ordering::SeqCst).to_le_bytes())?;

        let key_names = self.save_key_names(channel);
        let key_names = key_names.as_bytes();

        writer.write(&(key_names.len() as u32).to_le_bytes())?;
        writer.write(key_names)?;

        writer.write(&state.main_out.load(Ordering::SeqCst).to_le_bytes())?;
        writer.write(&state.linkage.data.load(Ordering::SeqCst).to_le_bytes())?;

        // append output length (4 bytes), then output
        vec.extend_from_slice(&(writer.len() as u32).to_le_bytes());
        vec.append(&mut writer);

        Ok(())
    }

    fn save_key_names(&self, channel: Option<u8>) -> String {
        let common = self.common();
        let keys = if let Some(channel) = channel {
            &common.multi_key_names[channel as usize]
        } else {
            &common.solo_key_names
        };

        let mut result = String::new();

        if let Some(keys) = keys.as_ref() {
            let mut keys = keys.iter().rev();

            result.push_str(keys.next().unwrap());

            for key in keys {
                result.push('\n');
                result.push_str(key);
            }
        }

        // failsafe; this shouldn't happen in any reasonable situation
        while result.len() > u32::MAX as usize {
            result.pop();
        }

        result
    }

    fn load_key_names(&self, buffer: String, channel: Option<u8>) {
        let mut common = self.common();

        let mut keys = KeyNames::new([const { String::new() }; 132]);
        let lines = buffer.lines();
        let mut i = 131;

        for key in lines {
            keys[i] = key.into();

            if i > 0 {
                i -= 1;
            } else {
                break;
            }
        }

        if let Some(channel) = channel {
            common.multi_key_names[channel as usize] = Some(keys);
        } else {
            common.solo_key_names = Some(keys);
        }

        drop(common);
        self.host().on_message(
            self.tag,
            plugin::message::NamesChanged(GetName::Semitone(0, 0)),
        );
    }

    // this is an absolute nightmare of backwards compatibility that traces
    // all the way back to the C++ implementation. i am in so much pain
    fn load_legacy(&self, reader: &mut plugin::StateReader, version: u32) {
        let mut buf_4 = [0u8; 4];
        let mut buf_usize = [0u8; size_of::<usize>()];

        let mut audiolock = self.audio();
        let mut audio = audiolock.deref_mut();

        for param in PARAM_LIST {
            reader.read_exact(&mut buf_4).unwrap();

            let mut paramval = i32::from_le_bytes(buf_4);

            if paramval == 0 {
                paramval = -1;
            }

            audio.state.set_param(*param, paramval as f32, None);
        }

        let preset_idx;

        if version >= 3 {
            let filename_size;

            // from version 7 onwards, usizes are stored as u32 for 32bit/64bit compatibility
            // these should never reasonable exceed 4 million anyway
            if version >= 7 {
                reader.read_exact(&mut buf_4).unwrap();
                filename_size = u32::from_le_bytes(buf_4) as usize;
            } else {
                reader.read_exact(&mut buf_usize).unwrap();
                filename_size = usize::from_le_bytes(buf_usize);
            }

            if filename_size != 0 {
                let mut filename_bytes = vec![0; filename_size];
                reader.read_exact(&mut filename_bytes).unwrap();

                if let Some(0) = filename_bytes.last() {
                    filename_bytes.pop();
                }

                let filename: PathBuf = String::from_utf8(filename_bytes).unwrap().into();

                drop(audiolock);

                match self.load_soundfont_blocking(filename.clone(), None) {
                    Ok(_) => {}
                    Err(_) => {
                        if let Ok(path) = locate_soundfont(filename.clone()) {
                            let _ = self.load_soundfont_blocking(path, None);
                        } else {
                            let located = self.host().on_message(
                                self.tag,
                                plugin::message::LocateDataFile(filename.to_string_lossy().into()),
                            );

                            if !located.is_empty() {
                                let _ = self.load_soundfont_blocking(located.into(), None).is_ok();
                            }
                        }
                    }
                };

                audiolock = self.audio();
                audio = audiolock.deref_mut();
            }

            if version >= 7 {
                reader.read_exact(&mut buf_4).unwrap();
                preset_idx = u32::from_le_bytes(buf_4) as usize
            } else {
                reader.read_exact(&mut buf_usize).unwrap();
                preset_idx = usize::from_le_bytes(buf_usize);
            }

            reader.read_exact(&mut buf_4).unwrap();
            audio
                .state
                .primary
                .reverb_out
                .store(i32::from_le_bytes(buf_4), Ordering::SeqCst);
            reader.read_exact(&mut buf_4).unwrap();
            audio
                .state
                .primary
                .chorus_out
                .store(i32::from_le_bytes(buf_4), Ordering::SeqCst);
            reader.read_exact(&mut buf_4).unwrap();
            audio.midi_port = i32::from_le_bytes(buf_4);
            reader.read_exact(&mut buf_4).unwrap();
            audio.midi_channel = i32::from_le_bytes(buf_4);
        } else {
            preset_idx = 0;
        }

        if version >= 4 {
            reader.read_exact(&mut buf_4).unwrap();

            let resampling = i32::from_le_bytes(buf_4);

            audio
                .state
                .primary
                .resampling
                .store(resampling, Ordering::SeqCst);
        }

        let mut preset_exists = true;

        if version >= 5 {
            let mut bool_buf = [0u8];

            reader.read_exact(&mut bool_buf).unwrap();
            preset_exists = bool_buf[0] != 0;

            reader.read_exact(&mut bool_buf).unwrap();
            audio
                .state
                .primary
                .filter_bypass
                .store(bool_buf[0] != 0, Ordering::SeqCst);
        }

        if version >= 6 {
            reader.read_exact(&mut buf_4).unwrap();
            audio
                .state
                .primary
                .reverb
                .store(i32::from_le_bytes(buf_4), Ordering::SeqCst);
            reader.read_exact(&mut buf_4).unwrap();
            audio
                .state
                .primary
                .chorus
                .store(i32::from_le_bytes(buf_4), Ordering::SeqCst);

            let reverb = audio.state.reverb(None);
            let chorus = audio.state.chorus(None);
            let sample_rate = audio.sample_rate;

            audio.reverb(None).set_mode(reverb, sample_rate);
            audio.chorus(None).set_mode(chorus, sample_rate);
        }

        if let Some(sf) = &*self.sf(None)
            && preset_exists
        {
            if let Some(preset) = sf.presets.get(preset_idx) {
                self.state
                    .set_param(SfltParam::BankNumber, preset.bank as f32, None);
                self.state
                    .set_param(SfltParam::PatchNumber, preset.preset as f32, None);
            }

            // 99% sure this is redundant nowadays
            self.try_send_message(SfltEngineMessage::StateLoaded(audio.state.clone()));
        }
    }

    fn get_key_name(&self, key: u8, channel: Option<u8>) -> String {
        if let Some(channel) = channel {
            if let Some(keys) = &self.common().multi_key_names[channel as usize] {
                return keys[key as usize].clone();
            }
        } else {
            if let Some(keys) = &self.common().solo_key_names {
                return keys[key as usize].clone();
            }
        }

        String::new()
    }

    fn update_all_presets(&self) {
        self.update_preset(None);

        for i in 0..16 {
            self.update_preset(Some(i));
        }
    }

    fn update_preset(&self, channel: Option<u8>) {
        if !CONFIG.read().unwrap().auto_find_preset {
            return;
        }

        if let Some(sf) = &*self.active_sf(channel) {
            let bank = self.state.param(SfltParam::BankNumber, channel) as u8;
            let patch = self.state.param(SfltParam::PatchNumber, channel) as u8;

            if let Some((bank, patch)) = find_valid_preset(sf, bank, patch) {
                self.state
                    .set_param(SfltParam::BankNumber, bank as f32, channel);
                self.state
                    .set_param(SfltParam::PatchNumber, patch as f32, channel);
            }
        }
    }
}

impl SfltAudio {
    fn voice_index(&self, tag: fpsdk::voice::Tag) -> Option<usize> {
        self.voices
            .iter()
            .position(|v| v.host_data.tag == Some(tag))
    }

    fn reverb(&mut self, channel: Option<u8>) -> &mut ReverbUnit {
        &mut self.reverb[if let Some(channel) = channel {
            channel as usize + 1
        } else {
            0
        }]
    }

    fn chorus(&mut self, channel: Option<u8>) -> &mut ChorusUnit {
        &mut self.chorus[if let Some(channel) = channel {
            channel as usize + 1
        } else {
            0
        }]
    }

    fn render(&mut self, output: &mut [[f32; 2]], host: &Host, tag: plugin::Tag) {
        self.ctx.settings.tweaks = self.state.engine_tweaks.load(Ordering::Relaxed);

        self.v_buf.resize(output.len(), [0.0; 2]);
        self.env_buf.resize(output.len(), 0.0);
        self.tmp_iv_buf.resize(output.len(), [0.0; 2]);
        self.iv_buf.resize(output.len(), 0.0);

        let voices = self.voices.iter_mut().chain(self.preview_note.as_mut());

        for channel in CHANNEL_ITER {
            let idx = channel_idx(channel);

            self.chorus[idx].input[0].clear();
            self.chorus[idx].input[1].clear();
            self.chorus[idx].input[0].resize(self.env_buf.len(), 0.0);
            self.chorus[idx].input[1].resize(self.env_buf.len(), 0.0);

            self.reverb[idx].input[0].clear();
            self.reverb[idx].input[1].clear();
            self.reverb[idx].input[0].resize(self.env_buf.len(), 0.0);
            self.reverb[idx].input[1].resize(self.env_buf.len(), 0.0);

            self.reverb[idx].set_mode(self.state.reverb(channel), self.sample_rate);
            self.chorus[idx].set_mode(self.state.chorus(channel), self.sample_rate);
        }

        let multi_timbral = self.state.multi_timbral();

        for voice in voices {
            let channel = if multi_timbral {
                Some(voice.host_data.channel)
            } else {
                None
            };

            let resampling = self.state.resampling(channel);
            let main_out = self.state.main_out(channel);

            let Some(mut inst_voices) = voice.inst_voices.take() else {
                continue;
            };

            let synth_overrides = &mut self.ctx.overrides;

            synth_overrides.modulation = self.state.param(SfltParam::Modulation, channel) as i32;
            synth_overrides.attack = self.state.param(SfltParam::Env2Attack, channel) as i32;
            synth_overrides.decay = self.state.param(SfltParam::Env2Decay, channel) as i32;
            synth_overrides.sustain = self.state.param(SfltParam::Env2Sustain, channel) as i32;
            synth_overrides.release = self.state.param(SfltParam::Env2Release, channel) as i32;
            synth_overrides.filter_fc =
                self.state.param(SfltParam::InitialFilterFc, channel) as i32;
            synth_overrides.lfo_2_amt = self.state.param(SfltParam::Lfo2Amount, channel) as i32;
            synth_overrides.lfo_2_del = self.state.param(SfltParam::Lfo2Delay, channel) as i32;
            synth_overrides.lfo_2_spd = self.state.param(SfltParam::Lfo2Speed, channel) as i32;
            synth_overrides.filter_bypass = self.state.filter_bypass(channel);

            let og_params = unsafe { &(*voice.host_data.params.ptr) };

            self.env_buf.fill(0.0);
            self.v_buf.fill([0.0; 2]);

            let init_linear = volume_to_velocity(og_params.init_levels.vol);
            let final_linear = volume_to_velocity(og_params.final_levels.vol);
            let mut channel_vol = 0.0;

            if init_linear != 0.0 {
                channel_vol = final_linear / init_linear;
            }

            let channel_vol_fl = velocity_to_fl_volume(channel_vol);
            let voice_vol = host.compute_l_r_vol(og_params.final_levels.pan, channel_vol_fl);

            if voice.first_rendering {
                voice.host_data.last_vol = (voice_vol[0], voice_vol[1]);
            }

            voice.has_active_voices = false;

            voice.pitch_offset = og_params.final_levels.pitch / 100.0 + (60.0 - voice.init_pitch);
            voice.note_on_velocity = init_linear;

            for iv in &mut inst_voices {
                let pan = iv.gen_values[Gen::Pan].sh_amount() as f32 / 500.0;
                let iv_vol = host.compute_l_r_vol(pan, 1.0);

                if voice.first_rendering {
                    iv.last_vol = (iv_vol[0], iv_vol[1]);
                }

                self.iv_buf.fill(0.0);

                if iv.vol_env.phase != EnvPhase::Stop {
                    voice.has_active_voices = true;
                }

                iv.update(voice, &mut self.ctx);

                iv.render_vol_envelope(&mut self.env_buf, self.sample_rate, &mut self.ctx);

                if iv.render(
                    voice,
                    &mut self.iv_buf,
                    &self.env_buf,
                    self.sample_rate,
                    resampling,
                    &mut self.ctx,
                ) {
                    self.tmp_iv_buf.fill([0.0; 2]);

                    host.add_wave_32fm_32fs_ramp(
                        &self.iv_buf,
                        &mut self.tmp_iv_buf,
                        iv_vol[0],
                        iv_vol[1],
                        &mut iv.last_vol.0,
                        &mut iv.last_vol.1,
                    );

                    // send to chorus unit
                    {
                        let mut gain =
                            iv.gen_values[Gen::ChorusEffectsSend].sh_amount() as f32 / 1000.0;

                        let chorus_send_override = self.state.param(SfltParam::ChorusSend, channel);

                        if chorus_send_override >= 0.0 {
                            gain = chorus_send_override.floor() / 100.0;
                        }

                        if gain != 0.0 && self.state.chorus(channel) != ChorusMode::Disabled {
                            for (i, smp) in self.tmp_iv_buf.iter().enumerate() {
                                self.chorus[channel_idx(channel)].input[0][i] +=
                                    smp[0] * gain * voice_vol[0];
                                self.chorus[channel_idx(channel)].input[1][i] +=
                                    smp[1] * gain * voice_vol[1];
                            }
                        }
                    }

                    // send to reverb unit
                    {
                        let mut gain =
                            iv.gen_values[Gen::ReverbEffectsSend].sh_amount() as f32 / 1000.0;

                        let reverb_send_override = self.state.param(SfltParam::ReverbSend, channel);

                        if reverb_send_override >= 0.0 {
                            gain = reverb_send_override.floor() / 100.0;
                        }

                        if gain != 0.0 && self.state.reverb(channel) != ReverbMode::Disabled {
                            for (i, smp) in self.tmp_iv_buf.iter().enumerate() {
                                self.reverb[channel_idx(channel)].input[0][i] +=
                                    smp[0] * gain * voice_vol[0];
                                self.reverb[channel_idx(channel)].input[1][i] +=
                                    smp[1] * gain * voice_vol[1];
                            }
                        }
                    }

                    for (out, smp) in self.v_buf.iter_mut().zip(self.tmp_iv_buf.iter().copied()) {
                        out[0] += smp[0];
                        out[1] += smp[1];
                    }
                }

                iv.render_mod_envelope(self.env_buf.len(), self.sample_rate, &mut self.ctx);
            }

            if !voice.has_active_voices {
                voice.inst_voices = Some(inst_voices);

                if let Some(tag) = voice.host_data.tag {
                    host.voice_handler().lock().unwrap().kill(tag);
                }

                continue;
            }

            voice.first_rendering = false;

            let mut main_out = if main_out != 0 {
                host.buffer(tag, Buffer::InsertWrite(main_out as isize), output.len())
            } else {
                None
            };

            host.add_wave_32fs_32fs_ramp(
                &self.v_buf,
                if let Some(main_out) = &mut main_out {
                    main_out
                } else {
                    &mut *output
                },
                voice_vol[0],
                voice_vol[1],
                &mut voice.host_data.last_vol.0,
                &mut voice.host_data.last_vol.1,
            );

            voice.inst_voices = Some(inst_voices);
        }

        for channel in CHANNEL_ITER {
            let reverb_mode = self.state.reverb(channel);
            let chorus_mode = self.state.chorus(channel);

            if reverb_mode != ReverbMode::Disabled {
                let reverb = &mut self.reverb[channel_idx(channel)];
                let reverb_out = self.state.reverb_out(channel);

                let mut reverb_out = if reverb_out != 0 {
                    host.buffer(tag, Buffer::InsertWrite(reverb_out as isize), output.len())
                } else {
                    None
                };

                reverb.process(
                    if let Some(reverb_out) = &mut reverb_out {
                        reverb_out
                    } else {
                        &mut *output
                    },
                    [1.0, 1.0],
                );
            }

            if chorus_mode != ChorusMode::Disabled {
                let chorus = &mut self.chorus[channel_idx(channel)];
                let chorus_out = self.state.chorus_out(channel);

                let mut chorus_out = if chorus_out != 0 {
                    host.buffer(tag, Buffer::InsertWrite(chorus_out as isize), output.len())
                } else {
                    None
                };

                chorus.process(
                    if let Some(chorus_out) = &mut chorus_out {
                        chorus_out
                    } else {
                        &mut *output
                    },
                    [1.0, 1.0],
                );
            }
        }
    }
}

fn channel_idx(channel: Option<u8>) -> usize {
    if let Some(channel) = channel {
        channel as usize + 1
    } else {
        0
    }
}

// for convenience
const CHANNEL_ITER: [Option<u8>; 17] = [
    None,
    Some(0),
    Some(1),
    Some(2),
    Some(3),
    Some(4),
    Some(5),
    Some(6),
    Some(7),
    Some(8),
    Some(9),
    Some(10),
    Some(11),
    Some(12),
    Some(13),
    Some(14),
    Some(15),
];

// SAFETY: fuck it we ball
unsafe impl Send for Sflt {}
unsafe impl Sync for Sflt {}

impl ReceiveVoiceHandler for Sflt {
    fn trigger(&self, params: fpsdk::voice::Params, tag: fpsdk::voice::Tag) -> fpsdk::voice::Tag {
        let pitch = params.init_levels.pitch / 100.0;
        let vol = (volume_to_velocity(params.init_levels.vol) * 127.0) as u8;

        let channel = self
            .host()
            .voice_handler()
            .lock()
            .unwrap()
            .on_event(tag, voice::Event::GetColor)
            .unwrap()
            .get::<usize>() as u8;

        let host_data = SfltFlVoiceData {
            params,
            tag: Some(tag),
            last_vol: (0.0, 0.0),
            channel,
        };

        let multitimbral = self.state.multi_timbral();
        let mut audio = self.audio();
        let preset = self.active_preset(if multitimbral { Some(channel) } else { None });

        let voice = Self::spawn_voice(
            &self.active_sf(if multitimbral { Some(channel) } else { None }),
            &mut audio.ctx,
            host_data,
            preset,
            pitch,
            vol,
        );

        // kill other voices in the same exclusive class
        for iv in voice.inst_voices.as_ref().unwrap() {
            let exclus_class = iv.gen_values[Gen::ExclusiveClass].w_amount();

            if exclus_class == 0 {
                continue;
            }

            for other in &mut audio.voices {
                if other.host_data.channel != voice.host_data.channel {
                    continue;
                }

                for other_iv in other.inst_voices.as_mut().unwrap() {
                    if other_iv.gen_values[Gen::ExclusiveClass].w_amount() == exclus_class {
                        other_iv.vol_env.phase = EnvPhase::Stop;
                    }
                }
            }
        }

        audio.voices.push_back(voice);

        if audio.polyphony != 0 && audio.voices.len() > audio.polyphony as usize {
            let mut deleted = audio.voices.pop_front().unwrap();

            deleted.release_resources(&mut audio.ctx);

            if let Some(tag) = deleted.host_data.tag {
                self.host().voice_handler().lock().unwrap().kill(tag);
            }
        }

        tag
    }

    fn release(&self, tag: voice::Tag) {
        let audio = &mut *self.audio();

        let v = audio
            .voices
            .get_mut(audio.voice_index(tag).unwrap())
            .unwrap();

        if v.released {
            return;
        }

        let mut inst_voices = v.inst_voices.take().unwrap();

        for iv in &mut inst_voices {
            iv.release(&mut audio.ctx);
        }

        v.released = true;
        v.inst_voices = Some(inst_voices);
    }

    fn kill(&self, tag: voice::Tag) {
        let mut audio = self.audio();

        if let Some(idx) = audio.voice_index(tag)
            && let Some(mut voice) = audio.voices.remove(idx)
        {
            voice.release_resources(&mut audio.ctx);
        }
    }
}

fn init() {
    ONCE.call_once(|| {
        let og_hook = panic::take_hook();

        panic::set_hook(Box::new(move |info| {
            panic_hook(info);
            og_hook(info);
        }));

        let _ = config::load_config();

        _init_log();
        info!("init log");
    });
}

fn panic_hook(info: &PanicHookInfo) {
    use std::backtrace::{Backtrace, BacktraceStatus};

    log::error!("panicked with error {:?}", info);

    let backtrace = Backtrace::capture();

    if backtrace.status() == BacktraceStatus::Captured {
        log::info!("backtrace:\n{backtrace}");
    }

    log::logger().flush();
}

fn _init_log() {
    use log::LevelFilter;

    let mut log_path = config::CONFIG_PATH.clone();
    log_path.push("log.txt");

    if cfg!(debug_assertions) {
        simple_logging::log_to_file(log_path, LevelFilter::Debug).unwrap();
    } else {
        simple_logging::log_to_file(log_path, LevelFilter::Info).unwrap();
    }
}

create_plugin!(Sflt);
