//! Audio over WebRTC: the source encoded to Opus and paced in real time, the core's Opus voice
//! decoded into the sink.

use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use rtc::media::Sample;
use tokio::sync::Mutex;
use tracing::{debug, warn};
use webrtc::media_stream::Track;
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::rtp_transceiver::RtpSender;

use crate::audio::{AudioSink, AudioSource, FRAME, Reframer, check_rate};
use crate::error::{Error, Result};

/// Sees the core's audio as it is played (a heartbeat, the waking's clock of the core's voice).
pub(crate) type Played = Arc<dyn Fn(&[i16]) + Send + Sync>;

/// Encodes mono PCM of any chunk length into 20 ms Opus packets.
pub(crate) struct Encoder {
    opus: opus::Encoder,
    frames: Reframer,
    out: Vec<u8>,
}

impl Encoder {
    pub(crate) fn new(sample_rate: u32) -> Result<Self> {
        let rate = check_rate(sample_rate)?;
        let opus = opus::Encoder::new(rate, opus::Channels::Mono, opus::Application::Voip)?;
        Ok(Self { opus, frames: Reframer::new(rate), out: vec![0; 4000] })
    }

    /// The Opus packets completed by `pcm` (none while less than 20 ms is buffered).
    pub(crate) fn push(&mut self, pcm: Vec<i16>) -> Result<Vec<Bytes>> {
        self.frames.push(pcm);
        let mut packets = Vec::new();
        while let Some(frame) = self.frames.pop() {
            let size = self.opus.encode(&frame, &mut self.out)?;
            packets.push(Bytes::copy_from_slice(&self.out[..size]));
        }
        Ok(packets)
    }
}

/// Decodes Opus packets (mono or stereo) into mono PCM at the sink's rate.
pub(crate) struct Decoder {
    opus: opus::Decoder,
    out: Vec<i16>,
}

impl Decoder {
    pub(crate) fn new(sample_rate: u32) -> Result<Self> {
        let rate = check_rate(sample_rate)?;
        Ok(Self {
            opus: opus::Decoder::new(rate, opus::Channels::Mono)?,
            out: vec![0; (rate / 1000 * 120) as usize], // the longest Opus packet: 120 ms
        })
    }

    pub(crate) fn decode(&mut self, packet: &[u8]) -> Result<&[i16]> {
        let samples = self.opus.decode(packet, &mut self.out, false)?;
        Ok(&self.out[..samples])
    }
}

/// What the samples of `track` are written with: its SSRC, and the payload type `sender` negotiated.
pub(crate) async fn negotiated(track: &TrackLocalStaticSample, sender: &dyn RtpSender) -> Result<(u32, u8)> {
    let payload_type = sender
        .get_parameters()
        .await?
        .rtp_parameters
        .codecs
        .first()
        .map(|codec| codec.payload_type)
        .ok_or(Error::Link("no codec negotiated"))?;
    let ssrc = *track.ssrcs().await.first().ok_or(Error::Link("the track has no SSRC"))?;
    Ok((ssrc, payload_type))
}

/// Sends the source to the core until it fails or the task is aborted.
pub(crate) async fn send(
    mut source: impl AudioSource,
    track: Arc<TrackLocalStaticSample>,
    sender: Arc<dyn RtpSender>,
) -> Result<()> {
    let (ssrc, payload_type) = negotiated(&track, sender.as_ref()).await?;
    let rate = source.sample_rate();
    let mut encoder = Encoder::new(rate)?;
    let started = Instant::now();
    let mut sent: u64 = 0;
    loop {
        // Paced by the samples sent: what a source returns at once (asleep, silence) goes out in real time.
        let due = started + Duration::from_secs_f64(sent as f64 / f64::from(rate));
        tokio::time::sleep_until(due.into()).await;
        let pcm = source.read().await?;
        sent += pcm.len() as u64;
        for packet in encoder.push(pcm)? {
            track
                .sample_writer(ssrc, payload_type)
                .write_sample(&Sample { data: packet, duration: FRAME, ..Sample::new(Instant::now()) })
                .await?;
        }
    }
}

/// Plays the core's track into the sink until the track ends; `played` sees each piece as it is
/// played.
pub(crate) async fn play(
    track: Arc<dyn TrackRemote>,
    sink: Arc<Mutex<Box<dyn AudioSink>>>,
    played: Played,
) -> Result<()> {
    let packets = futures_util::stream::unfold(track, |track| async move {
        loop {
            match track.poll().await? {
                TrackRemoteEvent::OnRtpPacket(packet) if !packet.payload.is_empty() => {
                    return Some((packet.payload, track));
                }
                TrackRemoteEvent::OnEnded => return None,
                _ => {}
            }
        }
    });
    voice(packets, sink, played).await?;
    debug!("the core's audio track ended");
    Ok(())
}

/// Plays the core's Opus `packets` into the sink, taking it for one packet at a time: the device's
/// own sounds (a cue) fit between two packets, never in the middle of one.
async fn voice(packets: impl Stream<Item = Bytes>, sink: Arc<Mutex<Box<dyn AudioSink>>>, played: Played) -> Result<()> {
    let mut decoder = Decoder::new(sink.lock().await.sample_rate())?;
    let mut packets = std::pin::pin!(packets);
    while let Some(packet) = packets.next().await {
        match decoder.decode(&packet) {
            Ok(pcm) => {
                sink.lock().await.write(pcm).await?;
                played(pcm);
            }
            Err(error) => warn!(%error, "an undecodable audio packet from the core"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::RecordingSink;
    use crate::i18n::Language;
    use crate::protocol::Meaning;
    use crate::speech::RecordedVoice;

    #[tokio::test(start_paused = true)]
    async fn the_chime_is_heard_between_the_core_s_packets_and_the_voice_goes_on() {
        // The core speaks a second of silence, a packet every 20 ms; a chime is asked halfway.
        let mut encoder = Encoder::new(48_000).unwrap();
        let packets: Vec<Bytes> = (0..50).flat_map(|_| encoder.push(vec![0; 960]).unwrap()).collect();
        let core = futures_util::stream::iter(packets).then(|packet| async move {
            tokio::time::sleep(FRAME).await;
            packet
        });
        let recording = RecordingSink::new();
        let sink: Arc<Mutex<Box<dyn AudioSink>>> = Arc::new(Mutex::new(Box::new(recording.clone())));
        let speech = RecordedVoice::new(sink.clone(), Language::En);
        let link = tokio::spawn(voice(core, sink, Arc::new(|_: &[i16]| {})));
        tokio::time::sleep(Duration::from_millis(500)).await;
        speech.cue(Meaning::Done);
        link.await.unwrap().unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let played = recording.played();
        let voice = 50 * 960;
        let chime = played.len() - voice;
        assert!(chime > 4_800, "the chime is heard whole: {chime} samples");
        let loud = |sample: &i16| sample.unsigned_abs() > 1_000;
        let first = played.iter().position(loud).unwrap();
        let last = played.iter().rposition(loud).unwrap();
        assert!(first < voice - 960 * 10, "while the core speaks, not after: sample {first} of {voice}");
        assert!(last - first < chime, "the chime whole, no packet of the core inside it");
    }

    #[test]
    fn audio_is_cut_in_20_ms_opus_packets_whatever_the_chunks() {
        let mut encoder = Encoder::new(48_000).unwrap();
        assert!(encoder.push(vec![0; 500]).unwrap().is_empty());
        assert_eq!(encoder.push(vec![0; 1420]).unwrap().len(), 2);
    }

    #[test]
    fn what_is_encoded_decodes_to_the_same_length() {
        let mut encoder = Encoder::new(16_000).unwrap();
        let tone: Vec<i16> = (0..320).map(|i| ((f64::from(i) * 0.3).sin() * 8000.0) as i16).collect();
        let packet = encoder.push(tone).unwrap().remove(0);
        let mut decoder = Decoder::new(16_000).unwrap();
        assert_eq!(decoder.decode(&packet).unwrap().len(), 320);
    }

    #[test]
    fn a_rate_opus_does_not_know_is_refused() {
        assert!(Encoder::new(44_100).is_err());
        assert!(Decoder::new(44_100).is_err());
    }
}
