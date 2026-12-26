use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{
    AudioPlan, BitstreamReader, BitstreamTracks, Bitstreaming, PassthroughError, PassthroughPlayer,
    PassthroughSink, Pump,
};
use crate::audio::AudioHandle;
use crate::audio_policy::AudioCodec;
use crate::frame_queue::DecodeCommand;
use crate::media_backend::MediaProviders;
use crate::media_info::MediaInfoHandle;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Handover {
    pub track: Option<u32>,
    pub position: Duration,
    pub speed: f32,
    pub playing: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PassthroughExit {
    Stop,
    Pcm(Handover),
    Refused(String),
}

const MAX_LEAD: Duration = Duration::from_millis(120);

const IDLE_PAUSE: Duration = Duration::from_millis(32);

pub struct PassthroughThread<'a> {
    pub url: &'a str,
    pub providers: &'a MediaProviders,
    pub bitstream: &'a Bitstreaming,
    pub pcm_channels: u32,
    pub handle: &'a AudioHandle,
    pub commands: &'a crossbeam_channel::Receiver<DecodeCommand>,
    pub stop: &'a Arc<AtomicBool>,
    pub media: Option<&'a MediaInfoHandle>,
}

type Player = PassthroughPlayer<Box<dyn PassthroughSink>>;

impl PassthroughThread<'_> {
    pub fn run(&self, from: Option<Handover>) -> (PassthroughExit, Option<BitstreamTracks>) {
        let (mut player, tracks) = match self.open(from) {
            Ok((Ok(player), tracks)) => (player, tracks),
            Ok((Err(why), tracks)) => return (PassthroughExit::Refused(why), Some(tracks)),
            Err(why) => return (PassthroughExit::Refused(why), None),
        };
        self.handle.set_bitstream(true);
        self.handle
            .update_status(|status| status.bitstream_refusal = None);
        self.publish(&player);
        tracing::info!(
            "Audio passthrough: {:?} on {:?}",
            player.codec(),
            player.carrier()
        );
        let exit = self.pump_loop(&mut player, &tracks, from);
        self.handle.set_bitstream(false);
        self.handle.clear_native_position();
        if let Some(media) = self.media {
            media.set_audio_out(None);
        }
        drop(player.into_parts());
        (exit, Some(tracks))
    }

    fn open(
        &self,
        from: Option<Handover>,
    ) -> Result<(Result<Player, String>, BitstreamTracks), String> {
        let route = self.bitstream.output.route();
        let preference = self.bitstream.preference;
        if let Some(why) = BitstreamTracks::closed(&route, preference) {
            return Err(why);
        }
        let mut reader = BitstreamReader::open_cancellable(
            self.url,
            self.providers,
            true,
            self.stop.clone(),
        )
        .map_err(|e| format!("the sound could not be opened for passthrough: {e}"))?;
        if let Some(origin) = self.handle.timeline_origin() {
            reader.adopt_origin(origin);
        }
        let opening = reader.track();
        if let Some(track) = from.and_then(|f| f.track) {
            reader.select_track(track).map_err(|e| e.to_string())?;
        }
        let track = reader.track();
        let tracks = BitstreamTracks::plan(
            &route,
            preference,
            self.pcm_channels,
            &reader.tracks(),
            opening,
        );
        let player = self.start(reader, &tracks, track);
        Ok((player, tracks))
    }

    fn start(
        &self,
        reader: BitstreamReader,
        tracks: &BitstreamTracks,
        track: u32,
    ) -> Result<Player, String> {
        if let Some(why) = tracks.refusal(track as usize) {
            return Err(why.to_string());
        }
        let start_time = reader.stream().start_time;
        let sink = self.bitstream.output.sink().map_err(|e| e.to_string())?;
        let mut player =
            PassthroughPlayer::open(reader, &tracks.caps, sink).map_err(|e| e.to_string())?;
        player.set_lip_sync_offset(self.bitstream.output.lip_sync_offset());
        self.handle.finalize_stream_pts_offset(start_time);
        if let Some(media) = self.media {
            media.update(|m| m.selected_audio = Some(track));
        }
        Ok(player)
    }

    fn publish(&self, player: &Player) {
        let source = player.source();
        let codec = AudioCodec::BITSTREAMS
            .into_iter()
            .find(|c| c.bitstream() == Some(player.codec()))
            .map_or("", AudioCodec::display);
        self.handle.update_status(|status| {
            status.codec = Some(codec.to_string());
            status.source_rate = source.sample_rate;
            status.source_channels = u32::from(source.channels);
        });
        if let Some(media) = self.media {
            media.set_audio_out(Some(crate::player_api::AudioOut {
                passthrough: true,
                codec: codec.to_string(),
                channels: u32::from(source.channels),
                atmos: player.object_audio(),
                sample_rate: Some(player.carrier().sample_rate),
            }));
        }
    }

    fn pump_loop(
        &self,
        player: &mut Player,
        tracks: &BitstreamTracks,
        from: Option<Handover>,
    ) -> PassthroughExit {
        let mut playing = from.is_some_and(|f| f.playing);
        let mut wall: Option<(Instant, Duration)> = None;
        let mut track = from.and_then(|f| f.track);
        let mut pending_seek: Option<Duration> = None;
        if let Some(at) = from.map(|f| f.position).filter(|p| !p.is_zero()) {
            pending_seek = Some(at);
            if let Err(e) = player.seek(at) {
                tracing::warn!("Audio passthrough seek failed: {e}");
            }
        }
        let resume_at =
            |pending: Option<Duration>| pending.unwrap_or_else(|| self.handle.position_for_sync());
        loop {
            if self.stop.load(Ordering::Acquire) {
                return PassthroughExit::Stop;
            }
            while let Ok(cmd) = self.commands.try_recv() {
                match cmd {
                    DecodeCommand::Stop => return PassthroughExit::Stop,
                    DecodeCommand::Play => playing = true,
                    DecodeCommand::Pause => {
                        playing = false;
                        wall = None;
                    }
                    DecodeCommand::Seek(position) => {
                        self.handle.clear_native_position();
                        wall = None;
                        pending_seek = Some(position);
                        if let Err(e) = player.seek(position) {
                            tracing::warn!("Audio passthrough seek failed: {e}");
                        }
                    }
                    DecodeCommand::SelectAudio(t) => {
                        let to_pcm = PassthroughExit::Pcm(Handover {
                            track: Some(t),
                            position: resume_at(pending_seek),
                            speed: 1.0,
                            playing,
                        });
                        if let Some(why) = tracks.refusal(t as usize) {
                            self.handle.update_status(|status| {
                                status.bitstream_refusal = Some(why.to_string())
                            });
                            return to_pcm;
                        }
                        match player.select_track(t, &tracks.caps) {
                            Ok(AudioPlan::Passthrough { .. }) => {
                                track = Some(t);
                                wall = None;
                                self.handle.clear_native_position();
                                self.publish(player);
                                if let Some(media) = self.media {
                                    media.update(|m| m.selected_audio = Some(t));
                                }
                            }
                            Ok(AudioPlan::Pcm { .. }) | Err(_) => return to_pcm,
                        }
                    }
                    DecodeCommand::SetSpeed(speed) if (speed - 1.0).abs() > f32::EPSILON => {
                        return PassthroughExit::Pcm(Handover {
                            track,
                            position: resume_at(pending_seek),
                            speed,
                            playing,
                        });
                    }
                    _ => {}
                }
            }
            player.set_muted(self.handle.is_muted());
            if !playing || self.handle.playback_epoch().is_none() {
                if let Err(e) = player.idle(IDLE_PAUSE) {
                    tracing::warn!("Audio passthrough sink: {e}");
                    std::thread::sleep(IDLE_PAUSE);
                }
                continue;
            }
            match player.pump() {
                Ok(Pump::Wrote) => {}
                Ok(Pump::Finished) => {
                    playing = false;
                    continue;
                }
                Err(PassthroughError::Sink(e)) => {
                    let why = format!("the bitstream output failed while playing: {e}");
                    tracing::warn!("Audio is decoded to PCM: {why}");
                    self.handle
                        .update_status(|status| status.bitstream_refusal = Some(why));
                    return PassthroughExit::Pcm(Handover {
                        track,
                        position: resume_at(pending_seek),
                        speed: 1.0,
                        playing,
                    });
                }
                Err(e) => {
                    tracing::warn!("Audio passthrough: {e}");
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
            }
            let Some(position) = player.position() else {
                continue;
            };
            pending_seek = None;
            self.handle
                .set_paced_position(position.max(Duration::from_micros(1)), MAX_LEAD);
            let (since, from) = *wall.get_or_insert((Instant::now(), position));
            let ahead = position
                .saturating_sub(from)
                .saturating_sub(since.elapsed());
            if ahead > MAX_LEAD {
                std::thread::sleep(ahead - MAX_LEAD);
            }
        }
    }
}
