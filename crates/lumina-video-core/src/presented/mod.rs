pub mod audio_plan;
mod check;
mod ndl_sink;
mod options;
mod platform_pcm;
mod player;
mod seam;
mod shown_position;
pub mod sound_output;
pub mod sync_watch;
pub mod video_feed;
pub use check::check_presented;
pub use ndl_sink::{FeedMode, NdlSink};
pub use options::{layer_sink, options_for, plan_tracks, video_codec_or_refusal, AudioPlanning};
pub use platform_pcm::{offered_audio, PlatformPcm, PLATFORM_PCM_CODEC, PLATFORM_ROUTE};
pub use player::{AudioOutputFactory, AudioRoute, Clock, PresentedPlayer, SyncRoute};
pub use seam::{hw_codec, packet_pts_us, VideoSeam};

pub use crate::player_api::{video_rect, Aspect, PresentedReading, VideoPlane, VideoRect};
