// `sflt-nih` is the VST3/CLAP version of SFLT, built with `nih-plug`.

use std::{
    f32::consts::PI,
    fs::File,
    io::Write,
    ops::Deref,
    panic::{self, PanicHookInfo},
    path::PathBuf,
    sync::{
        Arc, Mutex, Once, RwLock,
        atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering},
        mpsc::{SyncSender, sync_channel},
    },
};

use lerp::Lerp;
use nih_plug::{
    midi::control_change::{
        BANK_SELECT_LSB, BANK_SELECT_MSB, DATA_ENTRY_LSB, DATA_ENTRY_MSB,
        REGISTERED_PARAMETER_NUMBER_LSB, REGISTERED_PARAMETER_NUMBER_MSB,
    },
    params::persist::PersistentField,
    prelude::*,
    wrapper::state::ParamValue,
};
use nih_plug_egui::{EguiState, create_egui_editor};
use sflt_common::{
    config::{CONFIG, CONFIG_PATH, save_config},
    fx::{ChorusMode, ChorusUnit, ReverbMode, ReverbUnit},
    gui::{MessageHandler, SfltChannelBack, SfltEngineMessage, SfltUiMessage, SfltUiState},
    native_dialog::DialogBuilder,
    ringbuf::{
        HeapRb,
        traits::{Consumer, Split},
    },
    sfl2::{
        hi::{
            EngineTweak, EnvPhase, HostData, RenderContext, SoundFont, SynthOverrides,
            timecents_to_secs,
        },
        lo::{Gen, ResampleMethod},
    },
    *,
};

static ONCE: Once = Once::new();

const MAX_BLOCK_SIZE: usize = 64;
const MAX_POLY: usize = 128;

// little utility thing
trait MoveTowards {
    fn move_towards(self, other: Self, delta: Self) -> Self;
}

impl MoveTowards for f32 {
    fn move_towards(self, other: Self, delta: Self) -> Self {
        if self < other {
            (self + delta).min(other)
        } else if self > other {
            (self - delta).max(other)
        } else {
            self
        }
    }
}

impl MoveTowards for f64 {
    fn move_towards(self, other: Self, delta: Self) -> Self {
        if self < other {
            (self + delta).min(other)
        } else if self > other {
            (self - delta).max(other)
        } else {
            self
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
    });
}

fn panic_hook(info: &PanicHookInfo) {
    let mut file = CONFIG_PATH.clone();
    file.push("log-nih.txt");

    if let Ok(mut file) = File::create(file) {
        let _ = write!(file, "panicked with error: {info:?}");
        let _ = file.flush();
    }
}

fn try_load_soundfont(
    path: PathBuf,
    load_progress: Arc<AtomicU32>,
) -> std::io::Result<(PathBuf, Arc<SoundFont>)> {
    if let Some(sf) = try_fetch_soundfont(&path) {
        Ok((path, sf))
    } else {
        load_soundfont_into_db(path.clone(), load_progress).map(|sf| (path, sf))
    }
}

// where pan is between 0 and 1
fn pan_to_channel_amp(pan: f32) -> [f32; 2] {
    let pan = pan * PI / 2.0;

    [pan.cos(), pan.sin()]
}

struct MidiCCs {
    values: [AtomicU8; 128],
}

impl Default for MidiCCs {
    fn default() -> Self {
        MidiCCs {
            values: (0..128)
                .into_iter()
                .map(|i| match i {
                    // init MIDI CC Volume & Expression to 1.0
                    7 | 11 => AtomicU8::new(127),

                    // init MIDI CC Balance & Pan to 0.5
                    8 | 10 => AtomicU8::new(64),

                    _ => AtomicU8::new(0),
                })
                .collect::<Vec<_>>()
                .try_into()
                .unwrap(),
        }
    }
}

#[derive(Clone)]
struct SfltNihVoiceData {
    internal_id: u64,
    voice_id: Option<i32>,
    channel: u8,
    note: u8,
    pan: f32,
    poly_pitch_offset: f32,
    poly_volume: f32,
    poly_expression: f32,
    ccs: Arc<MidiCCs>,
    legato: Option<LegatoState>,
}

#[derive(Copy, Clone)]
struct LegatoState {
    last_pitch: f32,
    target_pitch: f32,
    last_vel: f32,
    target_vel: f32,
    t: f32,
    release_queued: bool,
}

impl HostData for SfltNihVoiceData {
    fn midi_cc_value(&self, cc: u8) -> u8 {
        self.ccs.values[cc as usize].load(Ordering::Relaxed)
    }
}

type SfltVoiceNih = sfl2::hi::Voice<SfltNihVoiceData>;

#[derive(Params)]
struct SfltNihParams {
    #[persist = "tuning"]
    master_tuning: AtomicF32,

    #[id = "reverb"]
    reverb_send: FloatParam,

    #[id = "chorus"]
    chorus_send: FloatParam,

    #[id = "modul"]
    modulation: FloatParam,

    #[id = "envatk"]
    env_2_attack: FloatParam,

    #[id = "envdec"]
    env_2_decay: FloatParam,

    #[id = "envsus"]
    env_2_sustain: FloatParam,

    #[id = "envrel"]
    env_2_release: FloatParam,

    #[id = "lfodel"]
    lfo_2_delay: FloatParam,

    #[id = "lfoamt"]
    lfo_2_amount: FloatParam,

    #[id = "lfospd"]
    lfo_2_speed: FloatParam,

    #[id = "cutoff"]
    initial_filter_fc: FloatParam,

    #[id = "legato"]
    legato_time: FloatParam,

    // we need bank & patch to be controllable by both MIDI and parameter,
    // so we expose "fake" bank & patch params that update the "true"
    // values when changed from the host
    #[id = "bank"]
    bank_param: FloatParam,

    #[id = "patch"]
    patch_param: FloatParam,

    #[persist = "bank"]
    bank: Arc<AtomicU8>,

    #[persist = "patch"]
    patch: Arc<AtomicU8>,

    #[persist = "bypass"]
    filter_bypass: AtomicBool,

    #[persist = "resamp"]
    resampling: AtomicI32,

    #[persist = "reverb"]
    reverb_mode: AtomicI32,

    #[persist = "chorus"]
    chorus_mode: AtomicI32,

    #[persist = "choout"]
    chorus_out: AtomicI32,

    #[persist = "revout"]
    reverb_out: AtomicI32,

    #[persist = "output"]
    main_out: AtomicI32,

    #[persist = "file"]
    file_path: Arc<std::sync::Mutex<Option<PathBuf>>>,

    #[persist = "bends"]
    pitch_bend_range: AtomicF32,

    #[persist = "poly"]
    polyphony: AtomicU32,

    #[persist = "mono"]
    monophonic: AtomicBool,

    // DEPRECATED: use legato_time instead
    #[persist = "glide"]
    glide_time: AtomicF32,

    #[persist = "tweaks"]
    engine_tweaks: AtomicU64,

    #[persist = "twkcnt"]
    tweak_count: AtomicI32,

    #[persist = "multi"]
    multi_timbral: AtomicBool,

    #[nested(array, group = "multis")]
    multi_states: [SfltNihMultiState; 16],

    sf: RwLock<Option<Arc<SoundFont>>>,
}

#[derive(Params, Default)]
struct SfltNihMultiState {
    #[persist = "revsnd"]
    reverb_send: AtomicF32,

    #[persist = "chosnd"]
    chorus_send: AtomicF32,

    #[persist = "revout"]
    reverb_out: AtomicI32,

    #[persist = "choout"]
    chorus_out: AtomicI32,

    #[persist = "output"]
    main_out: AtomicI32,

    #[persist = "modul"]
    modulation: AtomicF32,

    #[persist = "envatk"]
    env_2_attack: AtomicF32,

    #[persist = "envdec"]
    env_2_decay: AtomicF32,

    #[persist = "envsus"]
    env_2_sustain: AtomicF32,

    #[persist = "envrel"]
    env_2_release: AtomicF32,

    #[persist = "lfodel"]
    lfo_2_delay: AtomicF32,

    #[persist = "lfoamt"]
    lfo_2_amount: AtomicF32,

    #[persist = "lfospd"]
    lfo_2_speed: AtomicF32,

    #[persist = "cutoff"]
    initial_filter_fc: AtomicF32,

    #[persist = "bank"]
    bank: AtomicF32,

    #[persist = "patch"]
    patch: AtomicF32,

    #[persist = "bypass"]
    filter_bypass: AtomicBool,

    #[persist = "resamp"]
    resampling: AtomicI32,

    #[persist = "chorus"]
    chorus_mode: AtomicI32,

    #[persist = "reverb"]
    reverb_mode: AtomicI32,

    #[persist = "file"]
    file_path: std::sync::Mutex<Option<PathBuf>>,

    #[persist = "linkage"]
    data_linkage: NihDataLinkage,

    sf: RwLock<Option<Arc<SoundFont>>>,
}

impl SfltNihMultiState {
    fn set_param(&self, param: SfltParam, value: f32) {
        self.get_param(param).store(value, Ordering::Relaxed)
    }

    fn get_param(&self, param: SfltParam) -> &AtomicF32 {
        match param {
            SfltParam::ReverbSend => &self.reverb_send,
            SfltParam::ChorusSend => &self.chorus_send,
            SfltParam::Modulation => &self.modulation,
            SfltParam::Env2Attack => &self.env_2_attack,
            SfltParam::Env2Decay => &self.env_2_decay,
            SfltParam::Env2Sustain => &self.env_2_sustain,
            SfltParam::Env2Release => &self.env_2_release,
            SfltParam::Lfo2Delay => &self.lfo_2_delay,
            SfltParam::Lfo2Amount => &self.lfo_2_amount,
            SfltParam::Lfo2Speed => &self.lfo_2_speed,
            SfltParam::InitialFilterFc => &self.initial_filter_fc,
            SfltParam::PatchNumber => &self.patch,
            SfltParam::BankNumber => &self.bank,
            SfltParam::ParameterMax => panic!(),
        }
    }

    const fn new(perc: bool) -> Self {
        Self {
            reverb_send: AtomicF32::new(-1.0),
            chorus_send: AtomicF32::new(-1.0),
            reverb_out: AtomicI32::new(1),
            chorus_out: AtomicI32::new(2),
            main_out: AtomicI32::new(0),
            modulation: AtomicF32::new(-1.0),
            env_2_attack: AtomicF32::new(-1.0),
            env_2_decay: AtomicF32::new(-1.0),
            env_2_sustain: AtomicF32::new(-1.0),
            env_2_release: AtomicF32::new(-1.0),
            lfo_2_delay: AtomicF32::new(-1.0),
            lfo_2_amount: AtomicF32::new(-1.0),
            lfo_2_speed: AtomicF32::new(-1.0),
            initial_filter_fc: AtomicF32::new(-1.0),
            bank: AtomicF32::new(if perc { 128.0 } else { 0.0 }),
            patch: AtomicF32::new(0.0),
            filter_bypass: AtomicBool::new(false),
            resampling: AtomicI32::new(0),
            chorus_mode: AtomicI32::new(0),
            reverb_mode: AtomicI32::new(0),
            file_path: Mutex::new(None),
            data_linkage: NihDataLinkage(DataLinkage::new()),
            sf: RwLock::new(None),
        }
    }
}

impl SfltNihParams {
    fn get_active_sf(&self, channel: Option<u8>) -> Option<Arc<SoundFont>> {
        if let Some(channel) = channel {
            let state = &self.multi_states[channel as usize];

            let sf = state.sf.read().unwrap();

            if sf.is_some() {
                return sf.clone();
            }
        }

        self.sf.read().unwrap().clone()
    }

    fn get_param(&self, param: SfltParam) -> &FloatParam {
        match param {
            SfltParam::ReverbSend => &self.reverb_send,
            SfltParam::ChorusSend => &self.chorus_send,
            SfltParam::Modulation => &self.modulation,
            SfltParam::Env2Attack => &self.env_2_attack,
            SfltParam::Env2Decay => &self.env_2_decay,
            SfltParam::Env2Sustain => &self.env_2_sustain,
            SfltParam::Env2Release => &self.env_2_release,
            SfltParam::Lfo2Delay => &self.lfo_2_delay,
            SfltParam::Lfo2Amount => &self.lfo_2_amount,
            SfltParam::Lfo2Speed => &self.lfo_2_speed,
            SfltParam::InitialFilterFc => &self.initial_filter_fc,
            SfltParam::PatchNumber => &self.patch_param,
            SfltParam::BankNumber => &self.bank_param,
            SfltParam::ParameterMax => panic!(),
        }
    }
}

impl ArcNihParams {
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

        if let Some(sf) = self.get_active_sf(channel) {
            let bank = self.param(SfltParam::BankNumber, channel) as u8;
            let patch = self.param(SfltParam::PatchNumber, channel) as u8;

            if let Some((bank, patch)) = find_valid_preset(&sf, bank, patch) {
                if let Some(channel) = channel {
                    self.multi_states[channel as usize]
                        .bank
                        .store(bank as f32, Ordering::SeqCst);
                    self.multi_states[channel as usize]
                        .patch
                        .store(patch as f32, Ordering::SeqCst);
                } else {
                    self.bank.store(bank, Ordering::SeqCst);
                    self.patch.store(patch, Ordering::SeqCst);
                }
            }
        }
    }
}

// newtype hack to implement SfltStore (from sflt-common) for Arc<SfltNihParams>
#[derive(Clone)]
struct ArcNihParams(Arc<SfltNihParams>);

impl Deref for ArcNihParams {
    type Target = Arc<SfltNihParams>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Default)]
struct NihDataLinkage(DataLinkage);

impl PersistentField<'_, u32> for NihDataLinkage {
    fn map<F, R>(&self, f: F) -> R
    where
        F: Fn(&u32) -> R,
    {
        f(&self.0.data.load(Ordering::SeqCst))
    }

    fn set(&self, new_value: u32) {
        self.0.data.store(new_value, Ordering::SeqCst);
    }
}

impl SfltStore for ArcNihParams {
    fn soundfont(&self, channel: Option<u8>) -> impl Deref<Target = Option<Arc<SoundFont>>> {
        if let Some(channel) = channel {
            self.multi_states[channel as usize].sf.read().unwrap()
        } else {
            self.0.sf.read().unwrap()
        }
    }

    fn param(&self, param: SfltParam, channel: Option<u8>) -> f32 {
        if let Some(channel) = channel {
            let multi_state = &self.multi_states[channel as usize];

            if !multi_state.data_linkage.0.is_linked(param) {
                match param {
                    SfltParam::BankNumber => {
                        return multi_state.bank.load(Ordering::Relaxed) as f32;
                    }
                    SfltParam::PatchNumber => {
                        return multi_state.patch.load(Ordering::Relaxed) as f32;
                    }

                    _ => return multi_state.get_param(param).load(Ordering::Relaxed),
                }
            }
        }

        match param {
            SfltParam::BankNumber => self.bank.load(Ordering::Relaxed) as f32,
            SfltParam::PatchNumber => self.patch.load(Ordering::Relaxed) as f32,

            _ => self.get_param(param).value(),
        }
    }

    fn filter_bypass(&self, channel: Option<u8>) -> bool {
        if let Some(channel) = channel {
            self.multi_states[channel as usize]
                .filter_bypass
                .load(Ordering::Relaxed)
        } else {
            self.filter_bypass.load(Ordering::Relaxed)
        }
    }

    fn resampling(&self, channel: Option<u8>) -> ResampleMethod {
        ResampleMethod::try_from(if let Some(channel) = channel {
            self.multi_states[channel as usize]
                .resampling
                .load(Ordering::Relaxed)
        } else {
            self.resampling.load(Ordering::Relaxed)
        })
        .unwrap_or(ResampleMethod::Linear)
    }

    fn chorus(&self, channel: Option<u8>) -> fx::ChorusMode {
        fx::ChorusMode::from_raw(if let Some(channel) = channel {
            self.multi_states[channel as usize]
                .chorus_mode
                .load(Ordering::Relaxed)
        } else {
            self.chorus_mode.load(Ordering::Relaxed)
        })
        .unwrap_or(ChorusMode::Disabled)
    }

    fn reverb(&self, channel: Option<u8>) -> fx::ReverbMode {
        fx::ReverbMode::from_raw(if let Some(channel) = channel {
            self.multi_states[channel as usize]
                .reverb_mode
                .load(Ordering::Relaxed)
        } else {
            self.reverb_mode.load(Ordering::Relaxed)
        })
        .unwrap_or(ReverbMode::Disabled)
    }

    fn bend_range(&self) -> f32 {
        self.pitch_bend_range.load(Ordering::Relaxed)
    }

    fn polyphony(&self) -> u32 {
        self.polyphony.load(Ordering::Relaxed)
    }

    fn monophonic(&self) -> bool {
        self.monophonic.load(Ordering::Relaxed)
    }

    fn glide_time(&self) -> f32 {
        self.legato_time.value()
    }

    fn master_tuning(&self) -> f32 {
        self.master_tuning.load(Ordering::Relaxed)
    }

    fn multi_timbral(&self) -> bool {
        self.multi_timbral.load(Ordering::Relaxed)
    }

    fn reverb_out(&self, channel: Option<u8>) -> i32 {
        if let Some(channel) = channel {
            self.multi_states[channel as usize]
                .reverb_out
                .load(Ordering::Relaxed)
        } else {
            self.reverb_out.load(Ordering::Relaxed)
        }
    }

    fn chorus_out(&self, channel: Option<u8>) -> i32 {
        if let Some(channel) = channel {
            self.multi_states[channel as usize]
                .chorus_out
                .load(Ordering::Relaxed)
        } else {
            self.chorus_out.load(Ordering::Relaxed)
        }
    }

    fn main_out(&self, channel: Option<u8>) -> i32 {
        if let Some(channel) = channel {
            self.multi_states[channel as usize]
                .main_out
                .load(Ordering::Relaxed)
        } else {
            self.main_out.load(Ordering::Relaxed)
        }
    }

    fn linkage(&self, channel: u8) -> &DataLinkage {
        &self.multi_states[channel as usize].data_linkage.0
    }

    fn tweak(&self, tweak: EngineTweak) -> bool {
        (self.engine_tweaks.load(Ordering::Relaxed) & (1 << tweak as usize)) != 0
    }
}

struct SfltNihVoicer {
    voices: [Option<SfltVoiceNih>; MAX_POLY],
}

impl SfltNihVoicer {
    fn new() -> Self {
        SfltNihVoicer {
            voices: [0; MAX_POLY as usize].map(|_| None),
        }
    }

    fn for_matching_voices(
        &mut self,
        voice_id: Option<i32>,
        channel: u8,
        note: u8,
        mut p: impl FnMut(&mut SfltVoiceNih),
    ) {
        if voice_id.is_some() {
            for v in self.voices.iter_mut() {
                if let Some(voice) = v
                    && voice_id == voice.host_data.voice_id
                    && channel == voice.host_data.channel
                    && note == voice.host_data.note
                {
                    p(voice);
                }
            }
        } else {
            for v in self.voices.iter_mut() {
                if let Some(voice) = v
                    && channel == voice.host_data.channel
                    && note == voice.host_data.note
                {
                    p(voice);
                }
            }
        }
    }
}

enum BgTask {
    LibraryLocator,
    UnloadSoundFont(Option<u8>),
    LoadSoundFont(PathBuf, Option<u8>),
    LocateSoundFont(Option<u8>),
    SetUiHandle(SyncSender<SfltEngineMessage<ArcNihParams>>),
}

enum RpnState {
    None,
    BuildingRpnVal { value: u16, channel: u8 },
    BendRangeUpdate { msb: u8, lsb: u8 },
}

struct SfltNihMsgHandler {
    stored: Vec<SfltUiMessage>,
}

impl MessageHandler for SfltNihMsgHandler {
    fn handle_message(&mut self, msg: gui::SfltUiMessage) -> Option<gui::SfltUiMessage> {
        match msg {
            // store these for handling in Plugin::editor() callback below
            SfltUiMessage::LibraryPathLocator
            | SfltUiMessage::SoundFontLocator(..)
            | SfltUiMessage::ParamChanged(..)
            | SfltUiMessage::BendRangeChanged(..)
            | SfltUiMessage::GlideTimeChanged(..)
            | SfltUiMessage::MasterTuningChanged(..)
            | SfltUiMessage::FxTracksChanged(..)
            | SfltUiMessage::MainOutChanged(..)
            | SfltUiMessage::SoundFontChanged(..)
            | SfltUiMessage::SoundFontCleared(..) => {
                self.stored.push(msg);
                None
            }

            _ => Some(msg),
        }
    }
}

struct SfltNih {
    voicer: SfltNihVoicer,
    sample_rate: f32,
    params: ArcNihParams,
    channel_pitches: [f32; 16],

    next_internal_voice_id: u64,

    ctx: RenderContext,

    editor_state: Arc<EguiState>,
    ui_channel: Option<SfltChannelBack<ArcNihParams>>,

    preview_note: Option<SfltVoiceNih>,
    preview_preset: Option<usize>,

    rpn: RpnState,
    ccs: [Arc<MidiCCs>; 16],

    reverb: ReverbUnit,
    chorus: ChorusUnit,

    load_progress: Arc<AtomicU32>,
}

fn param_max(param: SfltParam) -> f32 {
    if unclamped_param_allowed(param) {
        get_param_max_value(param) as f32 * 10.0
    } else {
        get_param_max_value(param) as f32
    }
}

fn nih_param(param: SfltParam) -> FloatParam {
    let min = get_param_min_value(param) as f32;

    FloatParam::new(
        PARAM_NAMES[param as usize],
        min,
        FloatRange::Linear {
            min,
            max: param_max(param) as f32,
        },
    )
    .with_value_to_string(Arc::new(move |val| get_param_value_text(param, val as i32)))
}

impl Default for SfltNih {
    fn default() -> Self {
        let bank = Arc::new(AtomicU8::new(0));
        let patch = Arc::new(AtomicU8::new(0));

        let bank_clone = bank.clone();
        let patch_clone = patch.clone();

        let load_progress = Arc::new(AtomicU32::new(0));

        SfltNih {
            editor_state: EguiState::from_size(gui::WINDOW_WIDTH, gui::WINDOW_HEIGHT),
            voicer: SfltNihVoicer::new(),
            sample_rate: 44100.0,
            channel_pitches: [0.0; 16],

            params: ArcNihParams(
                SfltNihParams {
                    master_tuning: AtomicF32::new(0.0),
                    reverb_send: nih_param(SfltParam::ReverbSend),
                    chorus_send: nih_param(SfltParam::ChorusSend),
                    modulation: nih_param(SfltParam::Modulation),
                    env_2_attack: nih_param(SfltParam::Env2Attack),
                    env_2_decay: nih_param(SfltParam::Env2Decay),
                    env_2_sustain: nih_param(SfltParam::Env2Sustain),
                    env_2_release: nih_param(SfltParam::Env2Release),
                    lfo_2_delay: nih_param(SfltParam::Lfo2Delay),
                    lfo_2_amount: nih_param(SfltParam::Lfo2Amount),
                    lfo_2_speed: nih_param(SfltParam::Lfo2Speed),
                    legato_time: FloatParam::new(
                        "Legato slide length",
                        -10000.0,
                        FloatRange::Linear {
                            min: -10000.0,
                            max: 6000.0,
                        },
                    )
                    .with_value_to_string(Arc::new(move |val| {
                        format!("{:.2}s", timecents_to_secs(val as f64))
                    })),

                    initial_filter_fc: nih_param(SfltParam::InitialFilterFc),

                    // we have to do some bullshit to get these working as both params and MIDI
                    bank_param: nih_param(SfltParam::BankNumber).with_callback(Arc::new(
                        move |val| bank_clone.store(val as u8, Ordering::Relaxed),
                    )),

                    patch_param: nih_param(SfltParam::PatchNumber).with_callback(Arc::new(
                        move |val| patch_clone.store(val as u8, Ordering::Relaxed),
                    )),

                    bank,
                    patch,

                    filter_bypass: AtomicBool::new(false),
                    resampling: AtomicI32::new(ResampleMethod::Linear as i32),
                    chorus_mode: AtomicI32::new(ChorusMode::Disabled as i32),
                    reverb_mode: AtomicI32::new(ReverbMode::Disabled as i32),
                    reverb_out: AtomicI32::new(1),
                    chorus_out: AtomicI32::new(2),
                    main_out: AtomicI32::new(0),
                    file_path: Arc::new(Mutex::new(None)),
                    pitch_bend_range: AtomicF32::new(2.0),
                    polyphony: AtomicU32::new(32),
                    monophonic: AtomicBool::new(false),
                    engine_tweaks: AtomicU64::new(tweak_mask_newest()),
                    tweak_count: AtomicI32::new(EngineTweak::EngineTweakMax as i32),

                    glide_time: AtomicF32::new(-10000.0),
                    multi_states: [
                        SfltNihMultiState::new(false),
                        SfltNihMultiState::new(false),
                        SfltNihMultiState::new(false),
                        SfltNihMultiState::new(false),
                        SfltNihMultiState::new(false),
                        SfltNihMultiState::new(false),
                        SfltNihMultiState::new(false),
                        SfltNihMultiState::new(false),
                        SfltNihMultiState::new(false),
                        SfltNihMultiState::new(true), // percussion by default on channel 10
                        SfltNihMultiState::new(false),
                        SfltNihMultiState::new(false),
                        SfltNihMultiState::new(false),
                        SfltNihMultiState::new(false),
                        SfltNihMultiState::new(false),
                        SfltNihMultiState::new(false),
                    ],
                    multi_timbral: AtomicBool::new(false),
                    sf: RwLock::new(None),
                }
                .into(),
            ),

            next_internal_voice_id: 0,

            ctx: RenderContext::with_poly(MAX_POLY),
            ui_channel: None,

            rpn: RpnState::None,
            preview_note: None,
            preview_preset: None,
            ccs: <[Arc<MidiCCs>; 16]>::default(),

            reverb: ReverbUnit::default(),
            chorus: ChorusUnit::default(),
            load_progress,
        }
    }
}

impl Plugin for SfltNih {
    const NAME: &'static str = "SFLT";
    const VENDOR: &'static str = "ash taylor";
    const EMAIL: &'static str = "support@chordioid.com";
    const URL: &'static str = "https://estrobiologist.gumroad.com/l/sflt";
    const VERSION: &'static str = VERSION;

    const AUDIO_IO_LAYOUTS: &'static [AudioIOLayout] = &[AudioIOLayout {
        main_output_channels: NonZeroU32::new(2),
        aux_output_ports: &[
            // multi outs
            new_nonzero_u32(2), // 1
            new_nonzero_u32(2), // 2
            new_nonzero_u32(2), // 3
            new_nonzero_u32(2), // 4
            new_nonzero_u32(2), // 5
            new_nonzero_u32(2), // 6
            new_nonzero_u32(2), // 7
            new_nonzero_u32(2), // 8
            new_nonzero_u32(2), // 9
            new_nonzero_u32(2), // 10
            new_nonzero_u32(2), // 11
            new_nonzero_u32(2), // 12
            new_nonzero_u32(2), // 13
            new_nonzero_u32(2), // 14
            new_nonzero_u32(2), // 15
            new_nonzero_u32(2), // 16
        ],
        names: PortNames {
            aux_outputs: &[
                "Aux Out 1",
                "Aux Out 2",
                "Aux Out 3",
                "Aux Out 4",
                "Aux Out 5",
                "Aux Out 6",
                "Aux Out 7",
                "Aux Out 8",
                "Aux Out 9",
                "Aux Out 10",
                "Aux Out 11",
                "Aux Out 12",
                "Aux Out 13",
                "Aux Out 14",
                "Aux Out 15",
                "Aux Out 16",
            ],
            ..PortNames::const_default()
        },
        ..AudioIOLayout::const_default()
    }];

    const MIDI_INPUT: MidiConfig = MidiConfig::MidiCCs;

    type SysExMessage = ();

    type BackgroundTask = BgTask;

    fn params(&self) -> Arc<dyn Params> {
        self.params.0.clone()
    }

    fn filter_state(state: &mut PluginState) {
        let [major, minor, patch] = state
            .version
            .split('.')
            .map(|s| s.parse::<i32>().unwrap_or(0))
            .collect::<Vec<_>>()
            .try_into()
            .unwrap_or([0, 0, 0]);

        // update saved state
        if !matches!([major, minor, patch], [0, 0, 0]) {
            // update tweaks
            let tweak_count = state
                .fields
                .get("twkcnt")
                .map(|twkcnt| twkcnt.parse::<usize>().unwrap_or(0))
                .unwrap_or(0);
            let mask = u64::MAX << tweak_count;
            let compat_mask = tweak_mask_compat() & mask;

            if let Some(tweaks) = state.fields.get_mut("tweaks") {
                *tweaks = (tweaks.parse::<u64>().unwrap_or(0) & !mask | compat_mask).to_string();
            } else {
                state
                    .fields
                    .insert("tweaks".into(), compat_mask.to_string());
            }

            if major == 0 {
                if minor < 7 {
                    // migrate deprecated `glide_time` field to new `legato_time` parameter
                    let old_glide_time = state
                        .fields
                        .get("glide")
                        .unwrap_or(&"-10000.0".into())
                        .parse::<f64>()
                        .unwrap_or(-10000.0);

                    if old_glide_time > -10000.0 {
                        state
                            .params
                            .insert("legato".into(), ParamValue::F32(old_glide_time as f32));
                    }

                    // migrate parameters to new range starting at -1
                    for param in state.params.values_mut() {
                        let ParamValue::F32(param) = param else {
                            continue;
                        };

                        if *param == 0.0 {
                            *param = -1.0;
                        }
                    }

                    let multi_params = [
                        "revsnd", "chosnd", "envatk", "envdec", "envsus", "envrel", "modul",
                        "lfodel", "lfoamt", "lfospd", "cutoff",
                    ];

                    for i in 0..16 {
                        for param in multi_params {
                            let Some(param) = state.fields.get_mut(&format!("{param}_{i}")) else {
                                continue;
                            };

                            if param == "0.0" {
                                *param = "-1.0".into()
                            }
                        }
                    }
                }
            }
        }

        state.fields.insert(
            "twkcnt".into(),
            (EngineTweak::EngineTweakMax as i32).to_string(),
        );
    }

    fn task_executor(&mut self) -> TaskExecutor<Self> {
        // messy
        let sf_load_finished = |result,
                                channel,
                                params: &ArcNihParams,
                                ui_channel: &Arc<
            Mutex<Option<SyncSender<SfltEngineMessage<ArcNihParams>>>>,
        >| {
            match result {
                Ok((path, sf)) => {
                    if let Some(channel) = channel {
                        let state = &params.multi_states[channel as usize];

                        *state.sf.write().unwrap() = Some(sf);
                        *state.file_path.lock().unwrap() = Some(path);
                    } else {
                        *params.sf.write().unwrap() = Some(sf);
                        *params.file_path.lock().unwrap() = Some(path);
                    }

                    // update_preset
                    params.update_preset(channel);

                    if let Some(channel) = &mut *ui_channel.lock().unwrap() {
                        let _ = channel.send(SfltEngineMessage::SoundFontLoadFinished(Ok(())));
                    }
                }

                Err(_) => {
                    if let Some(channel) = channel {
                        let state = &params.multi_states[channel as usize];

                        *state.sf.write().unwrap() = None;
                        //*state.file_path.lock().unwrap() = None;
                    } else {
                        *params.sf.write().unwrap() = None;
                        //*params.file_path.lock().unwrap() = None;
                    }

                    if let Some(channel) = &mut *ui_channel.lock().unwrap() {
                        let _ = channel.send(SfltEngineMessage::SoundFontLoadFinished(Err(
                            "Failed to load SoundFont!".into(),
                        )));
                    }
                }
            }
        };

        let load_progress = self.load_progress.clone();
        let params = self.params.clone();
        let ui_channel = Arc::new(Mutex::new(None));

        Box::new(move |task| match task {
            BgTask::LibraryLocator => {
                let lock = CONFIG.read().unwrap();

                let result = DialogBuilder::file()
                    .set_location(&lock.library_path)
                    .set_title("Select library path...")
                    .open_single_dir()
                    .show();

                drop(lock);

                if let Ok(Some(result)) = result {
                    CONFIG.write().unwrap().library_path = result;
                    let _ = save_config();
                }
            }

            BgTask::SetUiHandle(handle) => {
                *ui_channel.lock().unwrap() = Some(handle);
            }

            BgTask::UnloadSoundFont(channel) => {
                if let Some(channel) = channel {
                    *params.multi_states[channel as usize].sf.write().unwrap() = None;
                } else {
                    *params.sf.write().unwrap() = None;
                }
            }

            BgTask::LoadSoundFont(path, channel) => {
                if let Some(channel) = &mut *ui_channel.lock().unwrap() {
                    let _ = channel.send(SfltEngineMessage::SoundFontLoadStarted);
                }

                let result = try_load_soundfont(path, load_progress.clone());

                sf_load_finished(result, channel, &params, &ui_channel);
            }

            BgTask::LocateSoundFont(channel) => {
                let path = CONFIG.read().unwrap().library_path.clone();
                let result = DialogBuilder::file()
                    .set_location(&path)
                    .add_filter("SoundFont files", [".sf2", ".sf3"])
                    .set_title("Select a SoundFont file...")
                    .open_single_file()
                    .show();

                if let Ok(Some(path)) = result {
                    if let Some(channel) = &mut *ui_channel.lock().unwrap() {
                        let _ = channel.send(SfltEngineMessage::SoundFontLoadStarted);
                    }

                    let result = try_load_soundfont(path, load_progress.clone());

                    sf_load_finished(result, channel, &params, &ui_channel);
                }
            }
        })
    }

    fn initialize(
        &mut self,
        _audio_io_layout: &AudioIOLayout,
        buffer_config: &BufferConfig,
        _context: &mut impl InitContext<Self>,
    ) -> bool {
        init();

        self.sample_rate = buffer_config.sample_rate;

        let pathlock = self.params.file_path.lock().unwrap();

        if let Some(path) = &*pathlock {
            let path = path.clone();

            drop(pathlock);

            if let Ok(path) = locate_soundfont(path) {
                self.load_soundfont_blocking(path, None);
            }
        } else {
            drop(pathlock);
        }

        for i in 0..16 {
            let Some(path) = self.params.multi_states[i as usize]
                .file_path
                .lock()
                .unwrap()
                .clone()
            else {
                continue;
            };

            if let Ok(path) = locate_soundfont(path) {
                self.load_soundfont_blocking(path, Some(i));
            }
        }

        self.params.update_all_presets();

        self.reverb
            .set_mode(self.params.reverb(None), self.sample_rate as u32);
        self.chorus
            .set_mode(self.params.chorus(None), self.sample_rate as u32);

        self.reverb.input[0].reserve(MAX_BLOCK_SIZE);
        self.reverb.input[1].reserve(MAX_BLOCK_SIZE);
        self.chorus.input[0].reserve(MAX_BLOCK_SIZE);
        self.chorus.input[1].reserve(MAX_BLOCK_SIZE);

        true
    }

    fn deactivate(&mut self) {
        self.clear_voices();
    }

    fn reset(&mut self) {
        self.clear_voices();
    }

    fn editor(&mut self, async_executor: AsyncExecutor<Self>) -> Option<Box<dyn Editor>> {
        // apparently Plugin::editor() gets called before Plugin::init() so call this here to get the library path
        init();

        let ui_rb = HeapRb::new(32);
        let (ui_prod, ui_cons) = ui_rb.split();
        let (engine_prod, engine_cons) = sync_channel(32);
        let state = SfltUiState::new(
            (ui_prod, engine_cons),
            self.params.clone(),
            SfltNihMsgHandler { stored: vec![] },
            self.load_progress.clone(),
        );

        async_executor.execute_background(BgTask::SetUiHandle(engine_prod.clone()));

        self.ui_channel = Some((ui_cons, engine_prod));

        let params = self.params.clone();
        let editor_state = self.editor_state.clone();

        create_egui_editor(
            self.editor_state.clone(),
            Arc::new(Mutex::new(state)),
            |ctx, state| gui::egui_build(ctx, &mut *state.lock().unwrap()),
            move |ctx, setter, state: &mut Arc<Mutex<SfltUiState<SfltNihMsgHandler, ArcNihParams>>>| {
                let mut state = state.lock().unwrap();

                // sucks sucks sucks sucks sucks sucks
                state.own_handle = editor_state.handle();

                gui::egui_update(ctx, &mut state);

                for msg in state.connection.handler.stored.drain(..) {
                    match msg {
                        SfltUiMessage::LibraryPathLocator => {
                            async_executor.execute_background(BgTask::LibraryLocator);
                        }

                        SfltUiMessage::SoundFontLocator(channel) => {
                            async_executor.execute_background(BgTask::LocateSoundFont(channel));
                        }

                        SfltUiMessage::ParamChanged(param, val, channel) => {
                            if let Some(channel) = channel {
                                let state = &params.multi_states[channel as usize];

                                match param {
                                    SfltParam::BankNumber => state.bank.store(val, Ordering::Relaxed),
                                    SfltParam::PatchNumber => state.patch.store(val, Ordering::Relaxed),
                                    _ => {}
                                }

                                state.set_param(param, val);
                            } else {
                                match param {
                                    SfltParam::BankNumber => params.bank.store(val as u8, Ordering::Relaxed),
                                    SfltParam::PatchNumber => params.patch.store(val as u8, Ordering::Relaxed),
                                    _ => {}
                                }

                                let param = params.get_param(param);
                                setter.begin_set_parameter(param);
                                setter.set_parameter(param, val);
                                setter.end_set_parameter(param);
                            }
                        }

                        SfltUiMessage::BendRangeChanged(range) => {
                            params.pitch_bend_range.store(range, Ordering::Relaxed);
                        }

                        SfltUiMessage::MonophonicChanged(value) => {
                            params.monophonic.store(value, Ordering::Relaxed);
                        }

                        SfltUiMessage::GlideTimeChanged(time) => {
                            let param = &params.legato_time;
                            setter.begin_set_parameter(param);
                            setter.set_parameter(param, time);
                            setter.end_set_parameter(param);
                        }

                        SfltUiMessage::MasterTuningChanged(tuning) => {
                            params.master_tuning.store(tuning, Ordering::Relaxed);
                        }

                        SfltUiMessage::FxTracksChanged(reverb, chorus, None) => {
                            params.reverb_out.store(reverb, Ordering::Relaxed);
                            params.chorus_out.store(chorus, Ordering::Relaxed);
                        }

                        SfltUiMessage::FxTracksChanged(reverb, chorus, Some(channel)) => {
                            params.multi_states[channel as usize].reverb_out.store(reverb, Ordering::Relaxed);
                            params.multi_states[channel as usize].chorus_out.store(chorus, Ordering::Relaxed);
                        }

                        SfltUiMessage::MainOutChanged(send, None) => {
                            params.main_out.store(send, Ordering::Relaxed);
                        }

                        SfltUiMessage::MainOutChanged(send, Some(channel)) => {
                            params.multi_states[channel as usize].main_out.store(send, Ordering::Relaxed);
                        }

                        SfltUiMessage::SoundFontChanged(path, channel) => {
                            async_executor.execute_background(BgTask::UnloadSoundFont(channel));
                            async_executor.execute_background(BgTask::LoadSoundFont(path, channel));
                        }

                        SfltUiMessage::SoundFontCleared(channel) => {
                            async_executor.execute_background(BgTask::UnloadSoundFont(channel));
                        }

                        _ => {}
                    }
                }
            },
        )
    }

    fn process(
        &mut self,
        buffer: &mut Buffer,
        aux: &mut AuxiliaryBuffers,
        context: &mut impl ProcessContext<Self>,
    ) -> ProcessStatus {
        self.process_ui_messages(context);

        let num_samples = buffer.samples();

        if buffer.is_empty() {
            return ProcessStatus::Normal;
        }

        let sample_rate = context.transport().sample_rate;

        let mut next_event = context.next_event();
        let mut block_start: usize = 0;
        let mut block_end: usize = MAX_BLOCK_SIZE.min(num_samples);

        let mut env_buf = [0.0; MAX_BLOCK_SIZE];
        let mut iv_buf = [0.0; MAX_BLOCK_SIZE];
        let mut tmp_iv_buf = [[0.0; 2]; MAX_BLOCK_SIZE];
        let mut v_buf = [[0.0; 2]; MAX_BLOCK_SIZE];

        self.ctx.settings.tweaks = self.params.engine_tweaks.load(Ordering::Relaxed);

        while block_start < num_samples {
            'events: loop {
                match next_event {
                    Some(event) if (event.timing() as usize) <= block_start => {
                        self.process_event(event, context);
                        next_event = context.next_event();
                    }

                    Some(event) if (event.timing() as usize) < block_end => {
                        block_end = event.timing() as usize;
                        break 'events;
                    }

                    _ => break 'events,
                };
            }

            buffer.as_slice()[0][block_start..block_end].fill(0.0);
            buffer.as_slice()[1][block_start..block_end].fill(0.0);

            let block_len = block_end - block_start;

            let env_buf = &mut env_buf[0..block_len];
            let iv_buf = &mut iv_buf[0..block_len];
            let tmp_iv_buf = &mut tmp_iv_buf[0..block_len];
            let v_buf = &mut v_buf[0..block_len];

            let bend_range = self.params.pitch_bend_range.load(Ordering::Relaxed) as f32;
            let glide_time = sfl2::hi::timecents_to_secs(self.params.glide_time() as f64) as f32;
            let monophonic = self.params.monophonic();

            for v in self.voicer.voices.iter_mut().filter_map(|v| v.as_mut()) {
                let channel = if self.params.multi_timbral() {
                    Some(v.host_data.channel)
                } else {
                    None
                };

                Self::update_overrides(&self.params, &mut self.ctx.overrides, channel);

                self.reverb
                    .set_mode(self.params.reverb(channel), self.sample_rate as u32);
                self.chorus
                    .set_mode(self.params.chorus(channel), self.sample_rate as u32);

                Self::render_voice(
                    v,
                    &self.channel_pitches,
                    env_buf,
                    iv_buf,
                    tmp_iv_buf,
                    v_buf,
                    buffer,
                    aux.outputs,
                    self.params.main_out(channel) as usize,
                    self.params.reverb_out(channel) as usize,
                    self.params.chorus_out(channel) as usize,
                    self.params.param(SfltParam::ReverbSend, channel),
                    self.params.param(SfltParam::ChorusSend, channel),
                    &mut self.reverb,
                    &mut self.chorus,
                    block_start,
                    sample_rate as u32,
                    bend_range,
                    glide_time,
                    monophonic,
                    self.params.master_tuning.load(Ordering::Relaxed),
                    self.params.resampling(channel),
                    &mut self.ctx,
                );
            }

            if let Some(v) = self.preview_note.as_mut() {
                Self::update_overrides(&self.params, &mut self.ctx.overrides, None);

                self.reverb
                    .set_mode(self.params.reverb(None), self.sample_rate as u32);
                self.chorus
                    .set_mode(self.params.chorus(None), self.sample_rate as u32);

                Self::render_voice(
                    v,
                    &self.channel_pitches,
                    env_buf,
                    iv_buf,
                    tmp_iv_buf,
                    v_buf,
                    buffer,
                    aux.outputs,
                    self.params.main_out(None) as usize,
                    self.params.reverb_out(None) as usize,
                    self.params.chorus_out(None) as usize,
                    self.params.param(SfltParam::ReverbSend, None),
                    self.params.param(SfltParam::ChorusSend, None),
                    &mut self.reverb,
                    &mut self.chorus,
                    block_start,
                    sample_rate as u32,
                    bend_range,
                    glide_time,
                    monophonic,
                    self.params.master_tuning.load(Ordering::Relaxed),
                    self.params.resampling(None),
                    &mut self.ctx,
                );

                if v.released && !v.has_active_voices {
                    v.release_resources(&mut self.ctx);
                    self.preview_note = None;
                }
            }

            for voice in &mut self.voicer.voices {
                match voice {
                    Some(v) if v.released && !v.has_active_voices => {
                        context.send_event(NoteEvent::VoiceTerminated {
                            timing: block_end as u32,
                            voice_id: v.host_data.voice_id,
                            channel: v.host_data.channel,
                            note: v.host_data.note,
                        });

                        v.release_resources(&mut self.ctx);
                        *voice = None;
                    }

                    _ => {}
                }
            }

            block_start = block_end;
            block_end = (block_start + MAX_BLOCK_SIZE).min(num_samples);
        }

        ProcessStatus::Normal
    }
}

impl SfltNih {
    fn update_overrides(
        params: &SfltNihParams,
        overrides: &mut SynthOverrides,
        channel: Option<u8>,
    ) {
        if let Some(channel) = channel {
            let state = &params.multi_states[channel as usize];

            overrides.attack = state.env_2_attack.load(Ordering::Relaxed) as i32;
            overrides.decay = state.env_2_decay.load(Ordering::Relaxed) as i32;
            overrides.sustain = state.env_2_sustain.load(Ordering::Relaxed) as i32;
            overrides.release = state.env_2_release.load(Ordering::Relaxed) as i32;
            overrides.lfo_2_amt = state.lfo_2_amount.load(Ordering::Relaxed) as i32;
            overrides.lfo_2_del = state.lfo_2_delay.load(Ordering::Relaxed) as i32;
            overrides.lfo_2_spd = state.lfo_2_speed.load(Ordering::Relaxed) as i32;
            overrides.filter_fc = state.initial_filter_fc.load(Ordering::Relaxed) as i32;
            overrides.modulation = state.modulation.load(Ordering::Relaxed) as i32;
            overrides.filter_bypass = state.filter_bypass.load(Ordering::Relaxed);
        } else {
            overrides.attack = params.env_2_attack.value() as i32;
            overrides.decay = params.env_2_decay.value() as i32;
            overrides.sustain = params.env_2_sustain.value() as i32;
            overrides.release = params.env_2_release.value() as i32;
            overrides.lfo_2_amt = params.lfo_2_amount.value() as i32;
            overrides.lfo_2_del = params.lfo_2_delay.value() as i32;
            overrides.lfo_2_spd = params.lfo_2_speed.value() as i32;
            overrides.filter_fc = params.initial_filter_fc.value() as i32;
            overrides.modulation = params.modulation.value() as i32;
            overrides.filter_bypass = params.filter_bypass.load(Ordering::Relaxed);
        }
    }

    fn get_preset(&self, channel: Option<u8>) -> Option<usize> {
        if let Some(channel) = channel {
            let state = &self.params.multi_states[channel as usize];
            let bank = self.params.param(SfltParam::BankNumber, Some(channel)) as u8;
            let patch = self.params.param(SfltParam::PatchNumber, Some(channel)) as u8;

            if let Some(sf) = state.sf.read().unwrap().as_ref() {
                sf.get_preset_idx(bank, patch)
            } else {
                self.params
                    .sf
                    .read()
                    .unwrap()
                    .as_ref()?
                    .get_preset_idx(bank, patch)
            }
        } else {
            self.params.sf.read().unwrap().as_ref()?.get_preset_idx(
                self.params.bank.load(Ordering::Relaxed),
                self.params.patch.load(Ordering::Relaxed),
            )
        }
    }

    fn render_voice(
        v: &mut SfltVoiceNih,
        channel_pitches: &[f32; 16],
        env_buf: &mut [f32],
        iv_buf: &mut [f32],
        tmp_iv_buf: &mut [[f32; 2]],
        v_buf: &mut [[f32; 2]],

        output: &mut Buffer<'_>,
        aux: &mut [Buffer<'_>],

        main_out: usize,
        reverb_out: usize,
        chorus_out: usize,
        reverb_override: f32,
        chorus_override: f32,
        reverb_unit: &mut ReverbUnit,
        chorus_unit: &mut ChorusUnit,

        output_offset: usize,
        sample_rate: u32,
        bend_range: f32,
        glide_time: f32,
        monophonic: bool,
        master_tuning: f32,
        resampling: ResampleMethod,
        ctx: &mut RenderContext,
    ) {
        v_buf.fill([0.0; 2]);

        v.has_active_voices = false;

        v.pitch_offset = channel_pitches[v.host_data.channel as usize] * bend_range;
        v.pitch_offset += v.host_data.poly_pitch_offset;
        v.pitch_offset += (master_tuning * 100.0).round() / 100.0;

        if monophonic {
            if let Some(legato) = v.host_data.legato.as_mut() {
                let legato_pitch = legato.last_pitch.lerp(legato.target_pitch, legato.t);
                let elapsed = env_buf.len() as f32 / sample_rate as f32;

                v.pitch_offset += legato_pitch - v.init_pitch;
                v.vel_offset = legato.last_vel.lerp(legato.target_vel, legato.t);
                v.vel_offset -= v.note_on_velocity;

                if glide_time == 0.0 {
                    legato.t = 1.0;
                } else {
                    legato.t = (legato.t + elapsed / glide_time).clamp(0.0, 1.0);
                }
            } else {
                return;
            }
        }

        chorus_unit.input[0].resize(iv_buf.len(), 0.0);
        chorus_unit.input[1].resize(iv_buf.len(), 0.0);
        reverb_unit.input[0].resize(iv_buf.len(), 0.0);
        reverb_unit.input[1].resize(iv_buf.len(), 0.0);

        let block_end = output_offset + v_buf.len();

        let mut inst_voices = v.inst_voices.take().unwrap();
        let mut v_panvol = pan_to_channel_amp((v.host_data.pan + 1.0) / 2.0);
        let ramp_spd = 100.0 / sample_rate as f32;
        let v_gain = v.host_data.poly_volume * v.host_data.poly_expression;

        v_panvol[0] *= v_gain;
        v_panvol[1] *= v_gain;

        for iv in &mut inst_voices {
            let pan = (iv.gen_values[Gen::Pan].sh_amount() as f32 / 500.0).clamp(-1.0, 1.0);
            let iv_panvol = pan_to_channel_amp((pan + 1.0) / 2.0);

            iv_buf.fill(0.0);
            env_buf.fill(0.0);

            if iv.vol_env.phase != EnvPhase::Stop {
                v.has_active_voices = true;
            }

            if v.first_rendering {
                iv.last_vol = (iv_panvol[0], iv_panvol[1]);
            }

            iv.update(&v, ctx);

            iv.render_vol_envelope(env_buf, sample_rate, ctx);

            if iv.render(v, iv_buf, &env_buf, sample_rate, resampling, ctx) {
                for (i, smpl) in iv_buf.into_iter().enumerate() {
                    tmp_iv_buf[i][0] = *smpl * iv.last_vol.0;
                    tmp_iv_buf[i][1] = *smpl * iv.last_vol.1;

                    chorus_unit.input[0][i] = tmp_iv_buf[i][0];
                    chorus_unit.input[1][i] = tmp_iv_buf[i][1];
                    reverb_unit.input[0][i] = tmp_iv_buf[i][0];
                    reverb_unit.input[1][i] = tmp_iv_buf[i][1];

                    // apply ramping

                    iv.last_vol.0 = iv.last_vol.0.move_towards(iv_panvol[0], ramp_spd);
                    iv.last_vol.1 = iv.last_vol.1.move_towards(iv_panvol[1], ramp_spd);
                }

                // chorus processing
                {
                    let mut gain =
                        iv.gen_values[Gen::ChorusEffectsSend].sh_amount() as f32 / 1000.0;

                    if chorus_override >= 0.0 {
                        gain = chorus_override.floor() / 100.0;
                    }

                    let gain = [gain * v_panvol[0], gain * v_panvol[1]];

                    Self::with_out_buffer(
                        output,
                        aux,
                        chorus_out,
                        output_offset,
                        block_end,
                        |buf| chorus_unit.process(buf, gain),
                    );
                }

                // reverb processing
                {
                    let mut gain =
                        iv.gen_values[Gen::ReverbEffectsSend].sh_amount() as f32 / 1000.0;

                    if reverb_override >= 0.0 {
                        gain = reverb_override.floor() / 100.0;
                    }

                    let gain = [gain * v_panvol[0], gain * v_panvol[1]];

                    Self::with_out_buffer(
                        output,
                        aux,
                        reverb_out,
                        output_offset,
                        block_end,
                        |buf| reverb_unit.process(buf, gain),
                    );
                }

                for (i, smpl) in tmp_iv_buf.into_iter().enumerate() {
                    v_buf[i][0] += smpl[0];
                    v_buf[i][1] += smpl[1];
                }
            }

            iv.render_mod_envelope(env_buf.len(), sample_rate as u32, ctx);
        }

        Self::with_out_buffer(output, aux, main_out, output_offset, block_end, |buf| {
            for (i, smpl) in v_buf.into_iter().enumerate() {
                buf[0][i] += smpl[0] * v_panvol[0];
                buf[1][i] += smpl[1] * v_panvol[1];
            }
        });

        v.first_rendering = false;
        v.inst_voices = Some(inst_voices);
    }

    fn with_out_buffer(
        out: &mut Buffer<'_>,
        aux: &mut [Buffer<'_>],
        output_track: usize,
        output_offset: usize,
        output_end: usize,
        f: impl FnOnce(&mut [&mut [f32]]),
    ) {
        if output_track != 0 {
            let [out_l, out_r] = aux[output_track - 1].as_slice() else {
                unreachable!()
            };

            let output = &mut [
                &mut out_l[output_offset..output_end],
                &mut out_r[output_offset..output_end],
            ];

            f(output.as_mut_slice())
        } else {
            let [out_l, out_r] = out.as_slice() else {
                unreachable!()
            };

            let output = &mut [
                &mut out_l[output_offset..output_end],
                &mut out_r[output_offset..output_end],
            ];

            f(output.as_mut_slice())
        }
    }

    fn create_voice(
        sf: &Option<Arc<SoundFont>>,
        ctx: &mut RenderContext,
        host_data: SfltNihVoiceData,
        preset_idx: Option<usize>,
        pitch: f32,
        vel: u8,
    ) -> SfltVoiceNih {
        if let (Some(sf), Some(preset)) = (sf, preset_idx) {
            sf.spawn_voice(host_data, preset, pitch, vel, ctx)
        } else {
            SoundFont::spawn_dummy_voice(host_data)
        }
    }

    fn process_event(&mut self, event: NoteEvent<()>, context: &mut impl ProcessContext<Self>) {
        match event {
            NoteEvent::NoteOn {
                timing,
                voice_id,
                channel,
                note,
                velocity,
            } => {
                self.start_voice(
                    context,
                    timing,
                    voice_id,
                    channel,
                    note,
                    (velocity * 127.0) as u8,
                );
                self.update_legato();
            }

            NoteEvent::NoteOff {
                voice_id,
                channel,
                note,
                ..
            } => {
                self.start_release_for_voices(voice_id, channel, note);
                self.update_legato();
            }

            NoteEvent::Choke {
                voice_id,
                channel,
                note,
                ..
            } => {
                self.voicer
                    .for_matching_voices(voice_id, channel, note, |voice| voice.choke());
            }

            NoteEvent::MidiPitchBend { channel, value, .. } => {
                self.channel_pitches[channel as usize] = (value - 0.5) * 2.0;
            }

            NoteEvent::MidiProgramChange {
                channel, program, ..
            } => {
                if self.params.multi_timbral() {
                    self.params.multi_states[channel as usize]
                        .patch
                        .store(program as f32, Ordering::Relaxed);
                } else {
                    self.params.patch.store(program, Ordering::Relaxed);
                }
            }

            NoteEvent::MidiCC {
                channel: cc_channel,
                cc,
                value: cc_val,
                ..
            } => {
                match cc {
                    BANK_SELECT_MSB => {
                        if self.params.multi_timbral() {
                            let state = &self.params.multi_states[cc_channel as usize];

                            state.bank.store(
                                ((state.bank.load(Ordering::Relaxed) as u8 & 127)
                                    + if cc_val != 0.0 { 128 } else { 0 })
                                    as f32,
                                Ordering::Relaxed,
                            );
                        } else {
                            self.params.bank.store(
                                (self.params.bank.load(Ordering::Relaxed) & 127)
                                    + if cc_val != 0.0 { 128 } else { 0 },
                                Ordering::Relaxed,
                            );
                        }
                    }

                    BANK_SELECT_LSB => {
                        if self.params.multi_timbral() {
                            let state = &self.params.multi_states[cc_channel as usize];

                            state.bank.store(
                                ((state.bank.load(Ordering::Relaxed) as u8 & 128)
                                    + (cc_val * 127.0) as u8)
                                    as f32,
                                Ordering::Relaxed,
                            );
                        } else {
                            self.params.bank.store(
                                (self.params.bank.load(Ordering::Relaxed) & 128)
                                    + (cc_val * 127.0) as u8,
                                Ordering::Relaxed,
                            );
                        }
                    }

                    // lotta complicated bullshit coming up
                    REGISTERED_PARAMETER_NUMBER_LSB => {
                        let cc_val = (cc_val * 127.0) as u16;

                        if cc_val == 0x7F {
                            // end of controller sequence, apply what we collected

                            match self.rpn {
                                RpnState::BendRangeUpdate { msb, lsb } => {
                                    let range = msb as f32 + (lsb as f32) / 100.0;

                                    self.params.pitch_bend_range.store(range, Ordering::Relaxed);
                                }

                                _ => {}
                            }

                            self.rpn = RpnState::None;
                        } else {
                            // collect controller sequence target into RpnState

                            if let RpnState::BuildingRpnVal { value, channel } = &mut self.rpn
                                && *channel == cc_channel
                            {
                                *value &= 0xFF00;
                                *value |= cc_val;
                            } else {
                                self.rpn = RpnState::BuildingRpnVal {
                                    value: cc_val,
                                    channel: cc_channel,
                                };
                            }
                        }
                    }

                    REGISTERED_PARAMETER_NUMBER_MSB => {
                        let cc_val = (cc_val * 127.0) as u16;

                        if cc_val != 0x7F {
                            let cc_val = cc_val << 8;

                            if let RpnState::BuildingRpnVal { value, channel } = &mut self.rpn
                                && *channel == cc_channel
                            {
                                *value &= 0x00FF;
                                *value |= cc_val;

                                match *value {
                                    // bend range update
                                    0x0000 => {
                                        self.rpn = RpnState::BendRangeUpdate { msb: 0, lsb: 0 };
                                    }

                                    _ => {}
                                }
                            } else {
                                self.rpn = RpnState::BuildingRpnVal {
                                    value: cc_val,
                                    channel: cc_channel,
                                };
                            }
                        }
                    }

                    DATA_ENTRY_LSB => match &mut self.rpn {
                        RpnState::BendRangeUpdate { lsb, .. } => {
                            *lsb = (cc_val * 127.0) as u8;
                        }

                        _ => {}
                    },

                    DATA_ENTRY_MSB => match &mut self.rpn {
                        RpnState::BendRangeUpdate { msb, .. } => {
                            *msb = (cc_val * 127.0) as u8;
                        }

                        _ => {}
                    },

                    _ => self.ccs[cc_channel as usize].values[cc as usize]
                        .store((cc_val * 127.0) as u8, Ordering::Relaxed),
                }
            }

            NoteEvent::PolyPan {
                voice_id,
                channel,
                note,
                pan,
                ..
            } => {
                self.voicer
                    .for_matching_voices(voice_id, channel, note, |voice| {
                        voice.host_data.pan = pan
                    });
            }

            NoteEvent::PolyTuning {
                voice_id,
                channel,
                note,
                tuning,
                ..
            } => {
                self.voicer
                    .for_matching_voices(voice_id, channel, note, |voice| {
                        voice.host_data.poly_pitch_offset = tuning
                    });
            }

            NoteEvent::PolyVolume {
                voice_id,
                channel,
                note,
                gain,
                ..
            } => {
                self.voicer
                    .for_matching_voices(voice_id, channel, note, |voice| {
                        voice.host_data.poly_volume = gain
                    });
            }

            NoteEvent::PolyExpression {
                voice_id,
                channel,
                note,
                expression,
                ..
            } => {
                self.voicer
                    .for_matching_voices(voice_id, channel, note, |voice| {
                        voice.host_data.poly_expression = expression
                    });
            }

            _ => {}
        }
    }

    fn update_legato(&mut self) {
        if !self.params.monophonic() {
            return;
        }

        let mut oldest_voices: [Option<usize>; 16] = [None; 16];
        let mut newest_voices: [Option<usize>; 16] = [None; 16];

        // find oldest and newest voices
        for (i, voice) in self.voicer.voices.iter().enumerate() {
            let Some(voice) = voice.as_ref() else {
                continue;
            };

            if voice.released {
                continue;
            }

            if let Some(oldest) = &mut oldest_voices[voice.host_data.channel as usize] {
                let oldest_v = self.voicer.voices[*oldest].as_ref().unwrap();

                if voice.host_data.internal_id < oldest_v.host_data.internal_id {
                    *oldest = i;
                }
            } else {
                oldest_voices[voice.host_data.channel as usize] = Some(i);
            }

            if let Some(newest) = &mut newest_voices[voice.host_data.channel as usize] {
                let newest_v = self.voicer.voices[*newest].as_ref().unwrap();

                if voice.host_data.internal_id > newest_v.host_data.internal_id {
                    *newest = i;
                }
            } else {
                newest_voices[voice.host_data.channel as usize] = Some(i);
            }
        }

        for pair in oldest_voices.iter().zip(newest_voices.iter()) {
            let (Some(oldest), Some(newest)) = pair else {
                continue;
            };

            let newest_v = self.voicer.voices[*newest].as_ref().unwrap();
            let new_note = newest_v.host_data.note;
            let new_vel = newest_v.note_on_velocity;

            let oldest_v = self.voicer.voices[*oldest].as_mut().unwrap();
            let legato = &mut oldest_v.host_data.legato;

            if let Some(legato) = legato
                && legato.release_queued
                && oldest == newest
            {
                if !oldest_v.released {
                    for iv in oldest_v.inst_voices.as_mut().unwrap() {
                        iv.release(&mut self.ctx);
                    }

                    oldest_v.released = true;
                }
            } else {
                *legato = match legato {
                    None => Some(LegatoState {
                        last_pitch: oldest_v.host_data.note as f32,
                        target_pitch: new_note as f32,
                        last_vel: oldest_v.note_on_velocity as f32,
                        target_vel: new_vel,
                        t: 0.0,
                        release_queued: false,
                    }),

                    Some(old_legato) => Some(LegatoState {
                        last_pitch: old_legato
                            .last_pitch
                            .lerp(old_legato.target_pitch, old_legato.t),
                        target_pitch: new_note as f32,
                        last_vel: old_legato
                            .last_vel
                            .lerp(old_legato.target_vel, old_legato.t),
                        target_vel: new_vel,
                        t: 0.0,
                        release_queued: old_legato.release_queued,
                    }),
                };
            }
        }
    }

    fn start_voice(
        &mut self,
        context: &mut impl ProcessContext<Self>,
        sample_offset: u32,
        voice_id: Option<i32>,
        channel: u8,
        note: u8,
        vel: u8,
    ) {
        let voice_data = SfltNihVoiceData {
            internal_id: self.next_internal_voice_id,
            channel,
            note,
            voice_id,
            pan: 0.0,
            poly_pitch_offset: 0.0,
            poly_volume: 1.0,
            poly_expression: 1.0,
            ccs: self.ccs[channel as usize].clone(),
            legato: None,
        };

        self.next_internal_voice_id = self.next_internal_voice_id.wrapping_add(1);

        let active_channel = if self.params.multi_timbral() {
            Some(channel)
        } else {
            None
        };
        let preset = self.get_preset(active_channel);

        let voice = Self::create_voice(
            &self.params.get_active_sf(active_channel),
            &mut self.ctx,
            voice_data,
            preset,
            note as f32,
            vel,
        );

        let poly = self.params.polyphony.load(Ordering::Relaxed) as usize;
        let voices = &mut self.voicer.voices[0..poly];

        // kill voices with same exclusive class
        voices.iter_mut().filter_map(|v| v.as_mut()).for_each(|v| {
            if voice.host_data.channel != v.host_data.channel {
                return;
            }

            for iv in voice.inst_voices.as_ref().unwrap() {
                let exclus_class = iv.gen_values[Gen::ExclusiveClass].w_amount();

                if exclus_class == 0 {
                    continue;
                }

                for iv in v.inst_voices.as_mut().unwrap() {
                    if iv.gen_values[Gen::ExclusiveClass].w_amount() == exclus_class {
                        iv.vol_env.phase = EnvPhase::Stop;
                    }
                }
            }
        });

        match voices.iter().position(|voice| voice.is_none()) {
            Some(free_voice_idx) => {
                voices[free_voice_idx] = Some(voice);
            }

            None => {
                // If there is no free voice, find and steal the oldest one
                // SAFETY: We can skip a lot of checked unwraps here since we already know all voices are in use

                // prioritize stealing released voices, then non-LegatoState voices, then all other voices
                let mut oldest_voice = unsafe {
                    voices
                        .iter_mut()
                        .filter(|voice| voice.as_ref().unwrap_unchecked().released)
                        .min_by_key(|voice| voice.as_ref().unwrap_unchecked().host_data.internal_id)
                };

                if oldest_voice.is_none() {
                    oldest_voice = unsafe {
                        voices
                            .iter_mut()
                            .filter(|voice| {
                                voice.as_ref().unwrap_unchecked().host_data.legato.is_none()
                            })
                            .min_by_key(|voice| {
                                voice.as_ref().unwrap_unchecked().host_data.internal_id
                            })
                    };
                }

                if oldest_voice.is_none() {
                    oldest_voice = unsafe {
                        voices.iter_mut().min_by_key(|voice| {
                            voice.as_ref().unwrap_unchecked().host_data.internal_id
                        })
                    }
                };

                let oldest_voice = oldest_voice.unwrap();

                // The stolen voice needs to be terminated so the host can reuse its modulation
                // resources
                {
                    let oldest_voice = oldest_voice.as_mut().unwrap();

                    oldest_voice.release_resources(&mut self.ctx);

                    context.send_event(NoteEvent::VoiceTerminated {
                        timing: sample_offset,
                        voice_id: oldest_voice.host_data.voice_id,
                        channel: oldest_voice.host_data.channel,
                        note: oldest_voice.host_data.note,
                    });
                }

                *oldest_voice = Some(voice);
            }
        }
    }

    fn start_release_for_voices(&mut self, voice_id: Option<i32>, channel: u8, note: u8) {
        self.voicer
            .for_matching_voices(voice_id, channel, note, |v| {
                if v.released {
                    return;
                }

                if let Some(legato) = &mut v.host_data.legato {
                    legato.release_queued = true;
                } else {
                    for iv in v.inst_voices.as_mut().unwrap() {
                        iv.release(&mut self.ctx);
                    }

                    v.released = true;
                }
            });
    }

    fn clear_voices(&mut self) {
        for voice in self.voicer.voices.iter_mut() {
            if let Some(v) = voice {
                v.release_resources(&mut self.ctx);
                *voice = None;
            }
        }
    }

    fn process_ui_messages(&mut self, _context: &mut impl ProcessContext<Self>) {
        if !self.ui_channel.is_some() {
            return;
        };

        while let Some(msg) = self.ui_channel.as_mut().unwrap().0.try_pop() {
            match msg {
                SfltUiMessage::EngineTweakChanged(tweak, enabled) => {
                    let bit = 1u64 << tweak as usize;

                    if enabled {
                        self.params.engine_tweaks.fetch_or(bit, Ordering::Relaxed);
                    } else {
                        self.params.engine_tweaks.fetch_and(!bit, Ordering::Relaxed);
                    }
                }

                SfltUiMessage::MultiTimbralChanged(multi) => {
                    self.params.multi_timbral.store(multi, Ordering::Relaxed);
                }

                SfltUiMessage::FilterBypassChanged(bypass, None) => {
                    self.params.filter_bypass.store(bypass, Ordering::Relaxed);
                }

                SfltUiMessage::FilterBypassChanged(bypass, Some(channel)) => {
                    self.params.multi_states[channel as usize]
                        .filter_bypass
                        .store(bypass, Ordering::Relaxed);
                }

                SfltUiMessage::ResamplingChanged(resampling, None) => {
                    self.params
                        .resampling
                        .store(resampling as i32, Ordering::Relaxed);
                }

                SfltUiMessage::ResamplingChanged(resampling, Some(channel)) => {
                    self.params.multi_states[channel as usize]
                        .resampling
                        .store(resampling as i32, Ordering::Relaxed)
                }

                SfltUiMessage::PolyphonyChanged(poly) => {
                    self.params.polyphony.store(poly, Ordering::Relaxed);
                    self.clear_voices();
                }

                SfltUiMessage::MonophonicChanged(value) => {
                    self.params.monophonic.store(value, Ordering::Relaxed);
                    self.clear_voices();
                }

                SfltUiMessage::FxChanged(reverb, chorus, None) => {
                    self.params
                        .reverb_mode
                        .store(reverb as i32, Ordering::Relaxed);
                    self.params
                        .chorus_mode
                        .store(chorus as i32, Ordering::Relaxed);
                    self.reverb.set_mode(reverb, self.sample_rate as u32);
                    self.chorus.set_mode(chorus, self.sample_rate as u32);
                }

                SfltUiMessage::FxChanged(reverb, chorus, Some(channel)) => {
                    self.params.multi_states[channel as usize]
                        .reverb_mode
                        .store(reverb as i32, Ordering::Relaxed);
                    self.params.multi_states[channel as usize]
                        .chorus_mode
                        .store(chorus as i32, Ordering::Relaxed);
                }

                SfltUiMessage::SetPreviewNote(preset) => {
                    if preset != self.preview_preset {
                        self.preview_preset = preset;

                        if let Some(preset) = preset {
                            let voice_data = SfltNihVoiceData {
                                internal_id: self.next_internal_voice_id,
                                channel: 0,
                                note: 60,
                                voice_id: None,
                                pan: 0.0,
                                poly_pitch_offset: 0.0,
                                poly_volume: 1.0,
                                poly_expression: 1.0,
                                ccs: self.ccs[0].clone(),
                                legato: None,
                            };

                            self.next_internal_voice_id += 1;

                            self.preview_note = Some(Self::create_voice(
                                &self.params.soundfont(None),
                                &mut self.ctx,
                                voice_data,
                                Some(preset),
                                60.0,
                                100,
                            ));
                        } else {
                            if let Some(v) = self.preview_note.as_mut()
                                && !v.released
                            {
                                for iv in v.inst_voices.as_mut().unwrap() {
                                    iv.release(&mut self.ctx);
                                }

                                v.released = true;
                            }
                        }
                    }
                }

                _ => {}
            }
        }
    }

    fn unload_soundfont(&self, channel: Option<u8>) {
        if let Some(channel) = channel {
            *self.params.multi_states[channel as usize]
                .sf
                .write()
                .unwrap() = None;
        } else {
            *self.params.sf.write().unwrap() = None;
        }
    }

    fn load_soundfont_blocking(&mut self, path: PathBuf, channel: Option<u8>) {
        self.unload_soundfont(channel);

        let result = try_load_soundfont(path, self.load_progress.clone());

        self.soundfont_load_finished(result, channel);
    }

    fn soundfont_load_finished(
        &mut self,
        result: std::io::Result<(PathBuf, Arc<SoundFont>)>,
        channel: Option<u8>,
    ) {
        match result {
            Ok((path, sf)) => {
                if let Some(channel) = channel {
                    let state = &self.params.multi_states[channel as usize];

                    *state.sf.write().unwrap() = Some(sf);
                    *state.file_path.lock().unwrap() = Some(path);
                } else {
                    *self.params.sf.write().unwrap() = Some(sf);
                    *self.params.file_path.lock().unwrap() = Some(path);
                }

                self.params.update_preset(channel);

                if let Some(channel) = &mut self.ui_channel {
                    let _ = channel
                        .1
                        .send(SfltEngineMessage::SoundFontLoadFinished(Ok(())));
                }
            }

            Err(_) => {
                if let Some(channel) = channel {
                    let state = &self.params.multi_states[channel as usize];

                    *state.sf.write().unwrap() = None;
                    //*state.file_path.lock().unwrap() = None;
                } else {
                    *self.params.sf.write().unwrap() = None;
                    //*self.params.file_path.lock().unwrap() = None;
                }

                if let Some(channel) = &mut self.ui_channel {
                    let _ = channel.1.send(SfltEngineMessage::SoundFontLoadFinished(Err(
                        "Failed to load SoundFont!".into(),
                    )));
                }
            }
        }
    }
}

impl ClapPlugin for SfltNih {
    const CLAP_ID: &'static str = "estrobiologist.sflt";

    const CLAP_DESCRIPTION: Option<&'static str> = Some("SFLT soundfont player");

    const CLAP_MANUAL_URL: Option<&'static str> = None;

    const CLAP_SUPPORT_URL: Option<&'static str> = None;

    const CLAP_FEATURES: &'static [ClapFeature] = &[ClapFeature::Instrument, ClapFeature::Sampler];

    const CLAP_POLY_MODULATION_CONFIG: Option<PolyModulationConfig> = Some(PolyModulationConfig {
        max_voice_capacity: MAX_POLY as u32,
        supports_overlapping_voices: true,
    });
}

impl Vst3Plugin for SfltNih {
    // you've found my secret code. congratulations
    const VST3_CLASS_ID: [u8; 16] = *b"ImSFLTingOutBaby";

    const VST3_SUBCATEGORIES: &'static [Vst3SubCategory] =
        &[Vst3SubCategory::Instrument, Vst3SubCategory::Sampler];
}

nih_export_clap!(SfltNih);
nih_export_vst3!(SfltNih);
