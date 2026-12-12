// Use the same lazy HTTP input and DSP decoder as /v1/player/play.
use super::{Block, Result};
use crate::{dsp::inject_dsp, handlers::create_track_with_dsp, state::AppState};
use songbird::input::{File, Input, codecs};
use std::{io::ErrorKind, path::Path, sync::Arc};
use symphonia::core::{audio::SampleBuffer, errors::Error};

pub(super) struct Source {
    pub title: String,
    pub duration: Option<u64>,
    pub pending: Vec<String>,
    input: Input,
}

impl Source {
    pub async fn open(
        state: &AppState,
        params: Arc<std::sync::RwLock<crate::dsp::DspParams>>,
        query: &str,
    ) -> Result<Self> {
        let path = Path::new(query);
        let (mut input, title, pending, duration) = if path.is_file() {
            let title = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            (
                Input::from(File::new(path.canonicalize()?)),
                title,
                vec![],
                None,
            )
        } else {
            if path.is_absolute()
                || query.starts_with("./")
                || query.starts_with("../")
                || query.starts_with('-')
            {
                return Err("Ruta no encontrada o consulta inválida".into());
            }
            let batch = state
                .resolver
                .resolve_playlist_batch(query, None, None, None, None, None)
                .await?;
            let mut meta = Arc::new(batch.first_track);
            let mut retried = false;
            let track = loop {
                match create_track_with_dsp(
                    state.http_client.clone(),
                    meta.stream_url.clone(),
                    meta.clone(),
                    params.clone(),
                    None,
                )
                .await
                {
                    Ok(track) => break track,
                    Err(status) => {
                        state.resolver.invalidate_stream(&meta.stream_url);
                        if retried
                            || !matches!(status.as_u16(), 403 | 404 | 410)
                            || meta.source_url == meta.stream_url
                        {
                            return Err(format!(
                                "HTTP {status} · No se pudo abrir el audio{}.",
                                if retried {
                                    " tras renovar el enlace"
                                } else {
                                    ""
                                }
                            )
                            .into());
                        }
                        retried = true;
                        let target = if query.starts_with("https://music.youtube.com/watch?")
                            && !batch.is_playlist
                        {
                            query
                        } else {
                            &meta.source_url
                        };
                        meta = Arc::new(
                            state
                                .resolver
                                .resolve_single(target, None, None, None, None)
                                .await
                                .map_err(|e| {
                                    format!("HTTP {status} · No se pudo renovar el enlace: {e}")
                                })?,
                        );
                    }
                }
            };
            let title = match &meta.author {
                Some(artist) => format!("{} · {artist}", meta.title),
                None => meta.title.clone(),
            };
            let duration = meta.duration_secs;
            (
                track.input,
                title,
                batch.remaining_entries.into_iter().map(|t| t.url).collect(),
                duration,
            )
        };
        if input.parsed().is_none() {
            input = input
                .make_playable_async(codecs::get_codec_registry(), codecs::get_probe())
                .await?;
            inject_dsp(
                input.parsed_mut().ok_or("Audio no compatible")?,
                params.clone(),
            );
        }
        let duration = duration.or_else(|| {
            let params = input.parsed()?.decoder.codec_params();
            Some(params.time_base?.calc_time(params.n_frames?).seconds)
        });
        Ok(Self {
            duration,
            input,
            title,
            pending,
        })
    }

    pub fn read(&mut self) -> Result<Option<Block>> {
        let parsed = self.input.parsed_mut().ok_or("Sin decodificador")?;
        loop {
            let packet = match parsed.format.next_packet() {
                Ok(packet) if packet.track_id() == parsed.track_id => packet,
                Ok(_) => continue,
                Err(Error::IoError(e)) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
                Err(e) => return Err(e.into()),
            };
            let params = parsed.decoder.codec_params();
            let position = params.time_base.map(|base| {
                let time = base.calc_time(packet.ts().saturating_sub(params.start_ts));
                time.seconds as f64 + time.frac
            });
            let audio = parsed.decoder.decode(&packet)?;
            if audio.frames() == 0 {
                continue;
            }
            let spec = *audio.spec();
            let channels = spec.channels.count();
            if !(1..=2).contains(&channels) || spec.rate == 0 {
                return Err("Solo se admite audio mono o estéreo".into());
            }
            let mut buf = SampleBuffer::<f32>::new(audio.frames() as u64, spec);
            buf.copy_interleaved_ref(audio);
            let mut block = Block {
                rate: spec.rate,
                position,
                ..Default::default()
            };
            for frame in buf.samples().chunks_exact(channels) {
                block.left.push(frame[0]);
                block.right.push(frame[channels - 1]);
            }
            return Ok(Some(block));
        }
    }
}
