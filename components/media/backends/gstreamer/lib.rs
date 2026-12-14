/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

pub mod audio_decoder;
pub mod audio_sink;
pub mod audio_stream_reader;
mod datachannel;
mod device_monitor;
pub mod media_capture;
mod media_source;
mod media_source_src;
pub mod media_stream;
mod media_stream_source;
pub mod player;
mod reaper;
mod registry_scanner;
mod render;
mod source;
pub mod webrtc;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, Weak};
use std::thread;
use std::vec::Vec;

use data_url::mime::Mime;
use device_monitor::GStreamerDeviceMonitor;
use gstreamer::prelude::*;
use log::warn;
use media_stream::GStreamerMediaStream;
use registry_scanner::GSTREAMER_REGISTRY_SCANNER;
use servo_base::generic_channel::GenericCallback;
use servo_media::{Backend, BackendDeInit, BackendInit, MediaInstanceError, SupportsMediaType};
use servo_media_audio::context::{AudioContext, AudioContextOptions};
use servo_media_audio::decoder::AudioDecoder;
use servo_media_audio::sink::AudioSinkError;
use servo_media_audio::{AudioBackend, AudioStreamReader};
use servo_media_player::audio::AudioRenderer;
use servo_media_player::context::PlayerGLContext;
use servo_media_player::video::VideoFrameRenderer;
use servo_media_player::{Player, PlayerEvent, StreamType};
use servo_media_streams::capture::MediaTrackConstraintSet;
use servo_media_streams::device_monitor::MediaDeviceMonitor;
use servo_media_streams::registry::MediaStreamId;
use servo_media_streams::{MediaOutput, MediaSocket, MediaStreamType};
use servo_media_traits::{BackendMsg, ClientContextId, MediaInstance};
use servo_media_webrtc::{WebRtcBackend, WebRtcController, WebRtcSignaller};

static BACKEND_BASE_TIME: LazyLock<gstreamer::ClockTime> =
    LazyLock::new(|| gstreamer::SystemClock::obtain().time());

static BACKEND_THREAD: OnceLock<bool> = OnceLock::new();

pub type WeakMediaInstance = Weak<Mutex<dyn MediaInstance>>;
pub type WeakMediaInstanceHashMap = HashMap<ClientContextId, Vec<(usize, WeakMediaInstance)>>;

pub struct GStreamerBackend {
    capture_mocking: AtomicBool,
    instances: Arc<Mutex<WeakMediaInstanceHashMap>>,
    /// The client contexts that are muted, for what they create from then on.
    muted_contexts: Mutex<HashSet<ClientContextId>>,
    next_instance_id: AtomicUsize,
    /// Channel to communicate media instances with its owner Backend.
    backend_chan: Arc<Mutex<Sender<BackendMsg>>>,
}

#[derive(Debug)]
#[allow(dead_code)]
pub struct ErrorLoadingPlugins<'a>(Vec<&'a str>);

/// Puts the software AV1 decoder ahead of every other AV1 decoder, hardware ones included.
///
/// Measured on an NVIDIA card playing a YouTube video in a content process: NVDEC opens a
/// CUDA context in every process that decodes, which made the process about 110 MB bigger
/// than dav1d with the settings in player.rs, and it took more CPU, not less.
/// The change only lives in this process's copy of the registry.
fn prefer_dav1d() {
    let Some(dav1d) = gstreamer::ElementFactory::find("dav1ddec") else {
        return;
    };
    let av1 = gstreamer::Caps::new_empty_simple("video/x-av1");
    let best_other = gstreamer::ElementFactory::factories_with_type(
        gstreamer::ElementFactoryType::DECODER | gstreamer::ElementFactoryType::MEDIA_VIDEO,
        gstreamer::Rank::NONE,
    )
    .iter()
    .filter(|factory| factory.name() != "dav1ddec" && factory.can_sink_any_caps(&av1))
    .map(|factory| factory.rank())
    .max();
    if let Some(rank) = best_other.filter(|rank| *rank >= dav1d.rank()) {
        dav1d.set_rank(rank + 1);
    }
}

/// Puts every NVDEC decoder behind the best software decoder for the same input, so that NVDEC
/// only decodes what nothing else can.
///
/// The CUDA context NVDEC opens costs the decoding process far more than its frames save. A
/// Twitch 1080p H.264 stream, where `nvh264dec` outranks `avdec_h264` by one, held 68 MB of
/// `/dev/nvidiactl` mappings plus 11 MB of libcuda in the content process. With `avdec_h264`
/// the process was 60 to 80 MB smaller and the browser used the same CPU.
/// The change only lives in this process's copy of the registry.
fn prefer_software_over_nvdec() {
    let decoders = gstreamer::ElementFactory::factories_with_type(
        gstreamer::ElementFactoryType::DECODER | gstreamer::ElementFactoryType::MEDIA_VIDEO,
        gstreamer::Rank::MARGINAL,
    );
    let is_nvdec = |factory: &gstreamer::ElementFactory| {
        factory.plugin_name().as_deref() == Some("nvcodec")
    };
    for nvdec in decoders.iter().filter(|factory| is_nvdec(factory)) {
        let inputs: Vec<gstreamer::Caps> = nvdec
            .static_pad_templates()
            .iter()
            .filter(|template| template.direction() == gstreamer::PadDirection::Sink)
            .map(|template| template.caps())
            .collect();
        let best_software = decoders
            .iter()
            .filter(|factory| !is_nvdec(factory))
            .filter(|factory| inputs.iter().any(|caps| factory.can_sink_any_caps(caps)))
            .map(|factory| factory.rank())
            .max();
        if let Some(rank) = best_software.filter(|rank| *rank <= nvdec.rank()) {
            nvdec.set_rank(rank - 1);
        }
    }
}

impl GStreamerBackend {
    pub fn init_with_plugins<'a, T: AsRef<str>>(
        plugin_dir: PathBuf,
        plugins: &'a [T],
    ) -> Result<Box<dyn Backend>, ErrorLoadingPlugins<'a>> {
        gstreamer::init().unwrap();

        // GStreamer between 1.19.1 and 1.22.7 will not send messages like "end of stream"
        // to GstPlayer unless there is a GLib main loop running somewhere. We should remove
        // this workaround when we raise of required version of GStreamer.
        // See https://github.com/servo/media/pull/393.
        let needs_background_glib_main_loop = {
            let (major, minor, micro, _) = gstreamer::version();
            (major, minor, micro) >= (1, 19, 1) && (major, minor, micro) <= (1, 22, 7)
        };

        if needs_background_glib_main_loop {
            BACKEND_THREAD.get_or_init(|| {
                thread::spawn(|| glib::MainLoop::new(None, false).run());
                true
            });
        }

        #[cfg(target_os = "linux")]
        {
            // Remove the va plugins that have some issues on certain platforms.
            // When the driver is fixed we will remove this.
            let registry = gstreamer::Registry::get();
            if let Some(plugin) = registry.find_plugin("va") {
                registry.remove_plugin(&plugin);
            }
            if let Some(plugin) = registry.find_plugin("vaapi") {
                registry.remove_plugin(&plugin);
            }
        }

        prefer_dav1d();
        prefer_software_over_nvdec();

        // This is a workaround for a race condition in GStreamer. Real fix is
        // in
        // https://gitlab.freedesktop.org/gstreamer/gstreamer/-/merge_requests/12194
        // . This will hold a connection to the server but it won't create
        // streams. This happens during READY -> PAUSED.
        #[cfg(target_os = "linux")]
        {
            static PULSESINK_KEEPALIVE: std::sync::OnceLock<Option<gstreamer::Element>> =
                std::sync::OnceLock::new();
            PULSESINK_KEEPALIVE.get_or_init(|| {
                let sink = gstreamer::ElementFactory::make("pulsesink").build().ok()?;
                sink.set_state(gstreamer::State::Ready).ok()?;
                Some(sink)
            });
        }

        let mut errors = vec![];
        for plugin in plugins {
            let mut path = plugin_dir.clone();
            path.push(plugin.as_ref());
            let registry = gstreamer::Registry::get();
            if gstreamer::Plugin::load_file(&path)
                .is_ok_and(|plugin| registry.add_plugin(&plugin).is_ok())
            {
                continue;
            }
            errors.push(plugin.as_ref());
        }

        if !errors.is_empty() {
            return Err(ErrorLoadingPlugins(errors));
        }

        type MediaInstancesVec = Vec<(usize, Weak<Mutex<dyn MediaInstance>>)>;
        let instances: HashMap<ClientContextId, MediaInstancesVec> = Default::default();
        let instances = Arc::new(Mutex::new(instances));

        let instances_ = instances.clone();
        let (backend_chan, recvr) = mpsc::channel();
        thread::Builder::new()
            .name("GStreamerBackend ShutdownThread".to_owned())
            .spawn(move || {
                match recvr.recv().unwrap() {
                    BackendMsg::Shutdown {
                        context,
                        id,
                        tx_ack,
                    } => {
                        let mut instances_ = instances_.lock().unwrap();
                        if let Some(vec) = instances_.get_mut(&context) {
                            vec.retain(|m| m.0 != id);
                            if vec.is_empty() {
                                instances_.remove(&context);
                            }
                        }
                        // tell caller we are done removing this instance
                        let _ = tx_ack.send(());
                    },
                };
            })
            .unwrap();

        Ok(Box::new(GStreamerBackend {
            capture_mocking: AtomicBool::new(false),
            instances,
            muted_contexts: Default::default(),
            next_instance_id: AtomicUsize::new(0),
            backend_chan: Arc::new(Mutex::new(backend_chan)),
        }))
    }

    fn is_muted(&self, id: &ClientContextId) -> bool {
        self.muted_contexts
            .lock()
            .is_ok_and(|muted| muted.contains(id))
    }

    fn media_instance_action(
        &self,
        id: &ClientContextId,
        cb: &dyn Fn(&dyn MediaInstance) -> Result<(), MediaInstanceError>,
    ) {
        let mut instances = self.instances.lock().unwrap();
        match instances.get_mut(id) {
            Some(vec) => vec.retain(|(_, weak)| match weak.upgrade() {
                Some(instance) => {
                    if cb(&*(instance.lock().unwrap())).is_err() {
                        warn!("Error executing media instance action");
                    }
                    true
                },
                _ => false,
            }),
            None => {
                warn!("Trying to exec media action on an unknown client context");
            },
        }
    }
}

impl Backend for GStreamerBackend {
    #[expect(clippy::redundant_clone, reason = "False positive")]
    fn create_player(
        &self,
        context_id: &ClientContextId,
        stream_type: StreamType,
        sender: GenericCallback<PlayerEvent>,
        renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
        audio_renderer: Option<Arc<Mutex<dyn AudioRenderer>>>,
        gl_context: Box<dyn PlayerGLContext>,
    ) -> Arc<Mutex<dyn Player>> {
        let id = self.next_instance_id.fetch_add(1, Ordering::Relaxed);
        let player = Arc::new(Mutex::new(player::GStreamerPlayer::new(
            id,
            context_id,
            self.backend_chan.clone(),
            stream_type,
            sender,
            renderer,
            audio_renderer,
            gl_context,
        )));
        if self.is_muted(context_id) &&
            player
                .lock()
                .is_ok_and(|player| MediaInstance::mute(&*player, true).is_err())
        {
            warn!("Could not mute a new player of a muted page");
        }
        let mut instances = self.instances.lock().unwrap();
        let entry = instances.entry(*context_id).or_default();
        entry.push((id, Arc::downgrade(&player).clone()));
        player
    }

    #[expect(clippy::redundant_clone, reason = "False positive")]
    fn create_audio_context(
        &self,
        client_context_id: &ClientContextId,
        options: AudioContextOptions,
    ) -> Result<Arc<Mutex<AudioContext>>, AudioSinkError> {
        let id = self.next_instance_id.fetch_add(1, Ordering::Relaxed);
        let audio_context =
            AudioContext::new::<Self>(id, client_context_id, self.backend_chan.clone(), options)?;

        if self.is_muted(client_context_id) &&
            MediaInstance::mute(&audio_context, true).is_err()
        {
            warn!("Could not mute a new audio context of a muted page");
        }

        let audio_context = Arc::new(Mutex::new(audio_context));

        let mut instances = self.instances.lock().unwrap();
        let entry = instances.entry(*client_context_id).or_default();
        entry.push((id, Arc::downgrade(&audio_context).clone()));

        Ok(audio_context)
    }

    fn create_webrtc(&self, signaller: Box<dyn WebRtcSignaller>) -> WebRtcController {
        WebRtcController::new::<Self>(signaller)
    }

    fn create_audiostream(&self) -> MediaStreamId {
        GStreamerMediaStream::create_audio()
    }

    fn create_videostream(&self) -> MediaStreamId {
        GStreamerMediaStream::create_video()
    }

    fn create_stream_output(&self) -> Box<dyn MediaOutput> {
        Box::new(media_stream::MediaSink::default())
    }

    fn create_stream_and_socket(
        &self,
        ty: MediaStreamType,
    ) -> (Box<dyn MediaSocket>, MediaStreamId) {
        let (id, socket) = GStreamerMediaStream::create_proxy(ty);
        (Box::new(socket), id)
    }

    fn create_audioinput_stream(&self, set: MediaTrackConstraintSet) -> Option<MediaStreamId> {
        if self.capture_mocking.load(Ordering::Acquire) {
            // XXXManishearth we should caps filter this
            return Some(self.create_audiostream());
        }
        media_capture::create_audioinput_stream(set)
    }

    fn create_videoinput_stream(&self, set: MediaTrackConstraintSet) -> Option<MediaStreamId> {
        if self.capture_mocking.load(Ordering::Acquire) {
            // XXXManishearth we should caps filter this
            return Some(self.create_videostream());
        }
        media_capture::create_videoinput_stream(set)
    }

    fn can_play_type(&self, media_type: &str) -> SupportsMediaType {
        if let Ok(mime) = media_type.parse::<Mime>() {
            let mime_type = format!("{}/{}", mime.type_, mime.subtype);
            let codecs = match mime.get_parameter("codecs") {
                Some(codecs) => codecs.split(',').map(|codec| codec.trim()).collect(),
                None => vec![],
            };

            if GSTREAMER_REGISTRY_SCANNER.is_container_type_supported(&mime_type) {
                if codecs.is_empty() {
                    return SupportsMediaType::Maybe;
                } else if GSTREAMER_REGISTRY_SCANNER.are_all_codecs_supported(&codecs) {
                    return SupportsMediaType::Probably;
                } else {
                    return SupportsMediaType::No;
                }
            }
        }
        SupportsMediaType::No
    }

    fn set_capture_mocking(&self, mock: bool) {
        self.capture_mocking.store(mock, Ordering::Release)
    }

    fn mute(&self, id: &ClientContextId, val: bool) {
        if let Ok(mut muted) = self.muted_contexts.lock() {
            if val {
                muted.insert(*id);
            } else {
                muted.remove(id);
            }
        }
        // Most pages have no media, so there being no instance is nothing to warn of.
        if self
            .instances
            .lock()
            .is_ok_and(|instances| !instances.contains_key(id))
        {
            return;
        }
        self.media_instance_action(
            id,
            &(move |instance: &dyn MediaInstance| instance.mute(val)),
        );
    }

    fn suspend(&self, id: &ClientContextId) {
        self.media_instance_action(id, &|instance: &dyn MediaInstance| instance.suspend());
    }

    fn resume(&self, id: &ClientContextId) {
        self.media_instance_action(id, &|instance: &dyn MediaInstance| instance.resume());
    }

    fn get_device_monitor(&self) -> Box<dyn MediaDeviceMonitor> {
        Box::new(GStreamerDeviceMonitor::new())
    }
}

impl AudioBackend for GStreamerBackend {
    type Sink = audio_sink::GStreamerAudioSink;
    fn make_decoder() -> Box<dyn AudioDecoder> {
        Box::new(audio_decoder::GStreamerAudioDecoder::new())
    }
    fn make_sink() -> Result<Self::Sink, AudioSinkError> {
        audio_sink::GStreamerAudioSink::new()
    }

    fn make_streamreader(
        id: MediaStreamId,
        sample_rate: f32,
    ) -> Result<Box<dyn AudioStreamReader + Send>, AudioSinkError> {
        let reader = audio_stream_reader::GStreamerAudioStreamReader::new(id, sample_rate)
            .map_err(AudioSinkError::Backend)?;
        Ok(Box::new(reader))
    }
}

impl WebRtcBackend for GStreamerBackend {
    type Controller = webrtc::GStreamerWebRtcController;

    fn construct_webrtc_controller(
        signaller: Box<dyn WebRtcSignaller>,
        thread: WebRtcController,
    ) -> Self::Controller {
        webrtc::construct(signaller, thread).expect("WebRTC creation failed")
    }
}

impl BackendInit for GStreamerBackend {
    fn init() -> Box<dyn Backend> {
        Self::init_with_plugins::<&str>(PathBuf::new(), &[]).unwrap()
    }
}

impl BackendDeInit for GStreamerBackend {
    fn deinit(&self) {
        let to_shutdown: Vec<(ClientContextId, usize)> = {
            let map = self.instances.lock().unwrap();
            map.iter()
                .flat_map(|(ctx, v)| v.iter().map(move |(id, _)| (*ctx, *id)))
                .collect()
        };

        for (ctx, id) in to_shutdown {
            let (tx_ack, rx_ack) = mpsc::channel();
            let _ = self
                .backend_chan
                .lock()
                .unwrap()
                .send(BackendMsg::Shutdown {
                    context: ctx,
                    id,
                    tx_ack,
                });
            let _ = rx_ack.recv();
        }
    }
}
