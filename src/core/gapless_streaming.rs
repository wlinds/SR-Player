// Gapless audio streaming with Symphonia decoder and DVR buffer

use crate::core::dvr_buffer::DvrBuffer;
use crate::core::utils::audio_buffer_to_i16;
use anyhow::{Context, Result};
use bytes::Bytes;
use crossbeam_channel;
use log::{error, info, warn};
use rodio::{OutputStream, OutputStreamHandle, Sink, Source};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use symphonia::core::codecs::{Decoder, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct StreamStats {
    pub bitrate_kbps: f32,
    pub buffer_bytes: usize,
    pub chunks_queued: usize,
    pub download_speed_kbps: f32,
    pub bytes_downloaded: usize,
    pub last_update: Instant,
}

impl StreamStats {
    pub fn new() -> Self {
        Self {
            bitrate_kbps: 0.0,
            buffer_bytes: 0,
            chunks_queued: 0,
            download_speed_kbps: 0.0,
            bytes_downloaded: 0,
            last_update: Instant::now(),
        }
    }
}

// Channel-based MediaSource bridging async downloads to sync Symphonia decoder
struct ChannelMediaSource {
    receiver: crossbeam_channel::Receiver<Bytes>,
    current_chunk: Option<Bytes>,
    current_position: usize,
    is_eof: bool,
}

impl ChannelMediaSource {
    fn new(receiver: crossbeam_channel::Receiver<Bytes>) -> Self {
        Self {
            receiver,
            current_chunk: None,
            current_position: 0,
            is_eof: false,
        }
    }
}

impl std::io::Read for ChannelMediaSource {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.is_eof {
            return Ok(0);
        }

        let mut total_read = 0;
        while total_read < buf.len() {
            if self.current_chunk.is_none()
                || self.current_position >= self.current_chunk.as_ref().unwrap().len()
            {
                match self.receiver.recv() {
                    Ok(chunk) => {
                        self.current_chunk = Some(chunk);
                        self.current_position = 0;
                    }
                    Err(_) => {
                        self.is_eof = true;
                        break;
                    }
                }
            }

            if let Some(ref chunk) = self.current_chunk {
                let to_copy = (chunk.len() - self.current_position).min(buf.len() - total_read);
                buf[total_read..total_read + to_copy].copy_from_slice(
                    &chunk[self.current_position..self.current_position + to_copy],
                );
                self.current_position += to_copy;
                total_read += to_copy;
            }
        }
        Ok(total_read)
    }
}

impl std::io::Seek for ChannelMediaSource {
    fn seek(&mut self, _pos: std::io::SeekFrom) -> std::io::Result<u64> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Cannot seek in live stream",
        ))
    }
}

impl MediaSource for ChannelMediaSource {
    fn is_seekable(&self) -> bool {
        false
    }
    fn byte_len(&self) -> Option<u64> {
        None
    }
}

// Custom rodio Source that pulls decoded samples from Symphonia
struct SymphoniaSource {
    format_reader: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    current_buffer: Option<Vec<i16>>,
    buffer_position: usize,
    sample_rate: u32,
    channels: u16,
}

impl SymphoniaSource {
    fn new(media_source: Box<dyn MediaSource>) -> Result<Self> {
        let mss = MediaSourceStream::new(media_source, Default::default());
        let mut hint = Hint::new();
        hint.with_extension("aac");

        let probed = symphonia::default::get_probe()
            .format(
                &hint,
                mss,
                &FormatOptions::default(),
                &MetadataOptions::default(),
            )
            .context("Failed to probe audio format")?;

        let format_reader = probed.format;
        let track = format_reader
            .default_track()
            .context("No audio tracks found")?;
        let track_id = track.id;
        let codec_params = &track.codec_params;
        let sample_rate = codec_params.sample_rate.context("No sample rate")?;
        let channels = codec_params.channels.context("No channels")?.count() as u16;

        info!("Detected audio: {}Hz, {} channels", sample_rate, channels);

        let decoder = symphonia::default::get_codecs()
            .make(&track.codec_params, &DecoderOptions::default())
            .context("Failed to create decoder")?;

        Ok(Self {
            format_reader,
            decoder,
            track_id,
            current_buffer: None,
            buffer_position: 0,
            sample_rate,
            channels,
        })
    }

    fn decode_next_packet(&mut self) -> Result<bool> {
        let packet = match self.format_reader.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Ok(false)
            }
            Err(e) => return Err(anyhow::anyhow!("Error reading packet: {}", e)),
        };

        if packet.track_id() != self.track_id {
            return Ok(true);
        }

        match self.decoder.decode(&packet) {
            Ok(decoded) => {
                self.current_buffer = Some(audio_buffer_to_i16(&decoded));
                self.buffer_position = 0;
                Ok(true)
            }
            Err(e) => {
                warn!("Decode error: {}", e);
                Ok(true)
            }
        }
    }
}

impl Iterator for SymphoniaSource {
    type Item = i16;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(ref buffer) = self.current_buffer {
                if self.buffer_position < buffer.len() {
                    let sample = buffer[self.buffer_position];
                    self.buffer_position += 1;
                    return Some(sample);
                }
            }
            match self.decode_next_packet() {
                Ok(true) => continue,
                Ok(false) => return None,
                Err(e) => {
                    error!("Decode error: {}", e);
                    return None;
                }
            }
        }
    }
}

impl Source for SymphoniaSource {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> u16 {
        self.channels
    }
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

enum StreamCommand {
    Stop,
}

pub struct GaplessPlayer {
    _stream: OutputStream,
    _stream_handle: OutputStreamHandle,
    command_tx: Option<mpsc::UnboundedSender<StreamCommand>>,
    download_handle: Option<JoinHandle<()>>,
    decoder_handle: Option<tokio::task::JoinHandle<()>>,
    stream_generation: Arc<AtomicU64>,
    current_generation: u64,
    http_client: reqwest::Client,
    sink: Arc<Mutex<Sink>>,
    stats: Arc<Mutex<StreamStats>>,
    live_buffer: Arc<DvrBuffer>,
    buffer_start_time: Arc<Mutex<Option<Instant>>>,
    is_at_live_edge: Arc<Mutex<bool>>,
}

impl GaplessPlayer {
    pub fn new_with_client(http_client: Option<reqwest::Client>) -> Result<Self> {
        let (stream, stream_handle) =
            OutputStream::try_default().context("Failed to create audio output stream")?;
        let sink = Sink::try_new(&stream_handle).context("Failed to create audio sink")?;

        let http_client = http_client.unwrap_or_else(|| {
            reqwest::Client::builder()
                .user_agent("SR-Player/3.0-Gapless")
                .pool_max_idle_per_host(5)
                .pool_idle_timeout(Duration::from_secs(90))
                .connect_timeout(Duration::from_secs(5))
                .tcp_keepalive(Some(Duration::from_secs(30)))
                .http2_keep_alive_interval(Some(Duration::from_secs(10)))
                .http2_keep_alive_timeout(Duration::from_secs(20))
                .build()
                .expect("Failed to create HTTP client")
        });

        Ok(Self {
            _stream: stream,
            _stream_handle: stream_handle,
            command_tx: None,
            download_handle: None,
            decoder_handle: None,
            stream_generation: Arc::new(AtomicU64::new(0)),
            current_generation: 0,
            http_client,
            sink: Arc::new(Mutex::new(sink)),
            stats: Arc::new(Mutex::new(StreamStats::new())),
            live_buffer: Arc::new(DvrBuffer::new()),
            buffer_start_time: Arc::new(Mutex::new(None)),
            is_at_live_edge: Arc::new(Mutex::new(true)),
        })
    }

    pub async fn start_stream(&mut self, url: String) -> Result<()> {
        info!("Starting gapless stream: {}", url);
        self.stop().await;

        self.current_generation += 1;
        self.stream_generation
            .store(self.current_generation, Ordering::SeqCst);
        let generation = self.current_generation;

        // Connect before spawning anything, so the caller finds out if there is no audio
        let connection = Self::connect_with_retry(&self.http_client, &url).await?;

        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (data_tx, data_rx) = crossbeam_channel::unbounded::<Bytes>();
        self.command_tx = Some(command_tx);

        self.download_handle =
            Some(self.spawn_download_task(url, connection, generation, command_rx, data_tx));
        self.decoder_handle = Some(self.spawn_decoder_task(generation, data_rx));

        Ok(())
    }

    fn spawn_download_task(
        &self,
        url: String,
        (response, is_finite): (reqwest::Response, bool),
        generation: u64,
        mut command_rx: mpsc::UnboundedReceiver<StreamCommand>,
        data_tx: crossbeam_channel::Sender<Bytes>,
    ) -> JoinHandle<()> {
        let gen_check = self.stream_generation.clone();
        let client = self.http_client.clone();
        let stats = self.stats.clone();
        let live_buffer = self.live_buffer.clone();
        let buffer_start_time = self.buffer_start_time.clone();
        let sink = self.sink.clone();

        tokio::spawn(async move {
            if gen_check.load(Ordering::SeqCst) != generation {
                return;
            }

            // Buffer initial data and start streaming with a fresh decoder channel
            let Some((mut response, mut data_tx, mut bytes_downloaded)) =
                Self::buffer_initial_data(response, &client, &url, generation, &gen_check, data_tx)
                    .await
            else {
                return;
            };

            let mut reconnect_count: u64 = 0;
            loop {
                if gen_check.load(Ordering::SeqCst) != generation {
                    break;
                }

                let stream_start = Instant::now();
                match Self::stream_chunks(
                    response,
                    generation,
                    &gen_check,
                    &mut command_rx,
                    &data_tx,
                    &stats,
                    &live_buffer,
                    &buffer_start_time,
                    &mut bytes_downloaded,
                    stream_start,
                    is_finite,
                )
                .await
                {
                    Ok(()) => break,
                    Err(()) => {
                        // Only reset reconnect count if stream was stable for 30+ seconds
                        let stream_duration = stream_start.elapsed();
                        if stream_duration > Duration::from_secs(30) {
                            reconnect_count = 0;
                        }

                        reconnect_count += 1;
                        if reconnect_count > 10 {
                            error!("Too many reconnects, giving up");
                            break;
                        }

                        // Exponential backoff: 1s, 2s, 4s, 8s, ... capped at 30s
                        let delay = Duration::from_secs((1 << (reconnect_count - 1)).min(30));
                        warn!(
                            "Stream interrupted after {:.1}s, reconnect attempt {} (backoff {}s)",
                            stream_duration.as_secs_f32(),
                            reconnect_count,
                            delay.as_secs()
                        );
                        tokio::time::sleep(delay).await;
                        let new_resp = match Self::connect_with_retry(&client, &url).await {
                            Ok((resp, _)) => resp,
                            Err(e) => {
                                error!("Reconnect failed: {:#}", e);
                                break;
                            }
                        };

                        // On reconnect, create a fresh data channel and decoder.
                        // The old decoder's state won't match the new stream's AAC frames,
                        // causing decode errors and audio glitches if we reuse it.
                        info!("Reconnected, resetting decoder for clean stream");
                        let (new_data_tx, new_data_rx) = crossbeam_channel::unbounded::<Bytes>();

                        let Some((buffered_resp, fresh_tx, fresh_bytes)) =
                            Self::buffer_initial_data(
                                new_resp,
                                &client,
                                &url,
                                generation,
                                &gen_check,
                                new_data_tx,
                            )
                            .await
                        else {
                            break;
                        };

                        // Spawn new decoder task with fresh channel
                        let new_gen_check = gen_check.clone();
                        let new_sink = sink.clone();
                        tokio::task::spawn_blocking(move || {
                            if new_gen_check.load(Ordering::SeqCst) != generation {
                                return;
                            }

                            let first_chunk = loop {
                                match new_data_rx.recv_timeout(Duration::from_secs(10)) {
                                    Ok(chunk) => break chunk,
                                    Err(_)
                                        if new_gen_check.load(Ordering::SeqCst) != generation =>
                                    {
                                        return
                                    }
                                    Err(_) => continue,
                                }
                            };

                            let mut media_source = Box::new(ChannelMediaSource::new(new_data_rx));
                            media_source.current_chunk = Some(first_chunk);

                            let symphonia_source = match SymphoniaSource::new(media_source) {
                                Ok(source) => source,
                                Err(e) => {
                                    error!(
                                        "Failed to create Symphonia source after reconnect: {}",
                                        e
                                    );
                                    return;
                                }
                            };

                            let sink_guard =
                                tokio::runtime::Handle::current().block_on(new_sink.lock());
                            // Clear stale audio from the old decoder before appending.
                            // Without this, the sink queues old buffered audio before
                            // the new live source, causing playback to "jump back".
                            sink_guard.clear();
                            sink_guard.append(symphonia_source);
                            sink_guard.play();
                            info!("Playback resumed after reconnect");
                        });

                        response = buffered_resp;
                        data_tx = fresh_tx;
                        bytes_downloaded = fresh_bytes;
                    }
                }
            }
        })
    }

    /// Buffer initial data from a response, handling reconnects during buffering.
    /// Returns the response (possibly reconnected), the data sender, and bytes downloaded.
    async fn buffer_initial_data(
        mut response: reqwest::Response,
        client: &reqwest::Client,
        url: &str,
        generation: u64,
        gen_check: &Arc<AtomicU64>,
        data_tx: crossbeam_channel::Sender<Bytes>,
    ) -> Option<(reqwest::Response, crossbeam_channel::Sender<Bytes>, usize)> {
        let mut bytes_downloaded = 0;
        let mut initial_buffer = Vec::new();
        while initial_buffer.len() < 2048 {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    bytes_downloaded += chunk.len();
                    initial_buffer.extend_from_slice(&chunk);
                }
                _ => {
                    response = match Self::connect_with_retry(client, url).await {
                        Ok((resp, _)) => resp,
                        Err(e) => {
                            error!("Reconnect failed while buffering: {:#}", e);
                            return None;
                        }
                    };
                    // Reset buffer on reconnect during initial buffering -- partial data
                    // from the old connection won't form valid AAC frames with new data
                    initial_buffer.clear();
                    bytes_downloaded = 0;
                }
            }
        }

        if gen_check.load(Ordering::SeqCst) != generation {
            return None;
        }

        if data_tx.send(Bytes::from(initial_buffer)).is_err() {
            return None;
        }

        Some((response, data_tx, bytes_downloaded))
    }

    async fn connect_with_retry(
        client: &reqwest::Client,
        url: &str,
    ) -> Result<(reqwest::Response, bool)> {
        let mut attempt = 1;
        loop {
            let error =
                match tokio::time::timeout(Duration::from_secs(5), client.get(url).send()).await {
                    Ok(Ok(resp)) if !resp.status().is_server_error() => {
                        // Retrying won't help if the server answers with something else than audio
                        Self::ensure_audio(&resp)?;
                        let is_finite = resp.content_length().is_some();
                        return Ok((resp, is_finite));
                    }
                    Ok(Ok(resp)) => anyhow::anyhow!("Server error: {}", resp.status()),
                    Ok(Err(e)) => e.into(),
                    Err(_) => anyhow::anyhow!("Connection timed out"),
                };
            if attempt == 3 {
                return Err(error.context(format!("Failed to connect to {} after 3 tries", url)));
            }
            tokio::time::sleep(Duration::from_millis(500 * attempt)).await;
            attempt += 1;
        }
    }

    /// SR answers dead stream links with an HTML page and status 200, so check both
    /// the status and the content type before handing the data to the decoder.
    fn ensure_audio(response: &reqwest::Response) -> Result<()> {
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!("{} returned {}", response.url(), status);
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        // Some servers send no type, or a generic one, for audio files
        let may_be_audio = content_type.is_empty()
            || content_type.starts_with("audio/")
            || content_type.starts_with("application/octet-stream");
        if !may_be_audio {
            anyhow::bail!(
                "{} returned {} instead of audio",
                response.url(),
                content_type
            );
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn stream_chunks(
        mut response: reqwest::Response,
        generation: u64,
        gen_check: &Arc<AtomicU64>,
        command_rx: &mut mpsc::UnboundedReceiver<StreamCommand>,
        data_tx: &crossbeam_channel::Sender<Bytes>,
        stats: &Arc<Mutex<StreamStats>>,
        live_buffer: &Arc<DvrBuffer>,
        buffer_start_time: &Arc<Mutex<Option<Instant>>>,
        bytes_downloaded: &mut usize,
        start_time: Instant,
        is_finite: bool,
    ) -> Result<(), ()> {
        loop {
            if gen_check.load(Ordering::SeqCst) != generation {
                return Ok(());
            }
            if let Ok(StreamCommand::Stop) = command_rx.try_recv() {
                return Ok(());
            }

            match tokio::time::timeout(Duration::from_secs(30), response.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    *bytes_downloaded += chunk.len();
                    if let Ok(mut s) = stats.try_lock() {
                        let elapsed = start_time.elapsed().as_secs_f32();
                        s.bytes_downloaded = *bytes_downloaded;
                        s.download_speed_kbps =
                            (*bytes_downloaded as f32 * 8.0) / (elapsed * 1000.0);
                        s.bitrate_kbps = s.download_speed_kbps;
                    }
                    live_buffer.push(chunk.clone()).await;
                    {
                        let mut bst = buffer_start_time.lock().await;
                        if bst.is_none() {
                            *bst = Some(Instant::now());
                        }
                    }
                    if data_tx.send(chunk).is_err() {
                        return Ok(());
                    }
                }
                Ok(Ok(None)) => return if is_finite { Ok(()) } else { Err(()) },
                Ok(Err(_)) | Err(_) => return Err(()),
            }
        }
    }

    fn spawn_decoder_task(
        &self,
        generation: u64,
        data_rx: crossbeam_channel::Receiver<Bytes>,
    ) -> tokio::task::JoinHandle<()> {
        let gen_check = self.stream_generation.clone();
        let sink = self.sink.clone();

        tokio::task::spawn_blocking(move || {
            if gen_check.load(Ordering::SeqCst) != generation {
                return;
            }

            let first_chunk = loop {
                match data_rx.recv_timeout(Duration::from_secs(10)) {
                    Ok(chunk) => break chunk,
                    Err(_) if gen_check.load(Ordering::SeqCst) != generation => return,
                    Err(_) => continue,
                }
            };

            let mut media_source = Box::new(ChannelMediaSource::new(data_rx));
            media_source.current_chunk = Some(first_chunk);

            let symphonia_source = match SymphoniaSource::new(media_source) {
                Ok(source) => source,
                Err(e) => {
                    error!("Failed to create Symphonia source: {}", e);
                    return;
                }
            };

            let sink_guard = tokio::runtime::Handle::current().block_on(sink.lock());
            sink_guard.append(symphonia_source);
            sink_guard.play();
            info!("Playback started!");
        })
    }

    pub async fn stop(&mut self) {
        if let Some(tx) = self.command_tx.take() {
            let _ = tx.send(StreamCommand::Stop);
        }
        if let Some(h) = self.download_handle.take() {
            h.abort();
        }
        if let Some(h) = self.decoder_handle.take() {
            h.abort();
        }
        self.sink.lock().await.stop();
        self.live_buffer.clear().await;
        *self.buffer_start_time.lock().await = None;
        *self.is_at_live_edge.lock().await = true;
    }

    pub fn get_stats(&self) -> StreamStats {
        self.stats
            .try_lock()
            .map(|s| s.clone())
            .unwrap_or_else(|_| StreamStats::new())
    }

    #[allow(dead_code)]
    pub async fn is_playing(&self) -> bool {
        let sink = self.sink.lock().await;
        !sink.is_paused() && !sink.empty()
    }

    pub fn pause(&self) {
        if let Ok(sink) = self.sink.try_lock() {
            sink.pause();
        }
    }
    pub fn resume(&self) {
        if let Ok(sink) = self.sink.try_lock() {
            sink.play();
        }
    }
    pub fn set_volume(&self, volume: f32) {
        if let Ok(sink) = self.sink.try_lock() {
            sink.set_volume(volume);
        }
    }

    pub async fn get_buffer_depth(&self) -> Duration {
        self.live_buffer.get_buffer_depth().await
    }

    pub async fn get_buffer_time_range(&self) -> (f32, f32) {
        if let Some(start_time) = *self.buffer_start_time.lock().await {
            let elapsed = start_time.elapsed().as_secs_f32();
            let depth = self.live_buffer.get_buffer_depth().await.as_secs_f32();
            (elapsed - depth, elapsed)
        } else {
            (0.0, 0.0)
        }
    }

    pub async fn can_seek_to(&self, offset_secs: f32) -> bool {
        let (oldest, newest) = self.get_buffer_time_range().await;
        offset_secs >= oldest && offset_secs <= newest
    }

    pub async fn get_buffer_data_from_offset(&self, offset_secs: f32) -> Result<Vec<u8>> {
        if self.buffer_start_time.lock().await.is_some() {
            if let Some(chunks) = self
                .live_buffer
                .get_from_offset(Duration::from_secs_f32(offset_secs))
                .await
            {
                return Ok(chunks.into_iter().flat_map(|c| c.to_vec()).collect());
            }
        }
        anyhow::bail!("No data available at offset {}", offset_secs)
    }

    pub async fn seek_to(&mut self, offset_secs: f32) -> Result<f32> {
        if !self.can_seek_to(offset_secs).await {
            anyhow::bail!("Cannot seek to {}: out of buffer range", offset_secs);
        }
        Ok(offset_secs)
    }

    pub async fn is_at_live_edge(&self) -> bool {
        *self.is_at_live_edge.lock().await
    }
    pub async fn set_at_live_edge(&self, at_live: bool) {
        *self.is_at_live_edge.lock().await = at_live;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// Serve one canned HTTP response on localhost and return its URL
    fn serve_once(status: &'static str, content_type: &'static str) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/stream", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let _ = socket.read(&mut [0u8; 1024]);
            let _ = write!(
                socket,
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata"
            );
        });
        url
    }

    async fn connect(status: &'static str, content_type: &'static str) -> Result<()> {
        let url = serve_once(status, content_type);
        GaplessPlayer::connect_with_retry(&reqwest::Client::new(), &url)
            .await
            .map(|_| ())
    }

    #[tokio::test]
    async fn accepts_audio() {
        assert!(connect("200 OK", "audio/aac").await.is_ok());
        assert!(connect("200 OK", "audio/mpeg").await.is_ok());
    }

    #[tokio::test]
    async fn rejects_html_page_and_missing_stream() {
        let error = connect("200 OK", "text/html; charset=utf-8")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("instead of audio"));
        assert!(connect("404 Not Found", "audio/aac").await.is_err());
    }

    /// Decodes a few seconds from every channel we have an address for.
    /// Run with: cargo test -- --ignored live_channels_decode
    #[tokio::test]
    #[ignore]
    async fn live_channels_decode_to_sound() {
        let channels = tokio::task::spawn_blocking(|| {
            crate::core::api::SrApiClient::new()
                .unwrap()
                .get_channels()
                .unwrap()
        })
        .await
        .unwrap();

        let checks = channels
            .into_iter()
            .filter(|channel| channel.channel_type != "Extrakanaler")
            .map(|channel| async move {
                let url = crate::core::live_streams::stream_url(&channel);
                let result = decode_start(&url).await;
                (channel.name, url, result)
            });
        let results = futures_util::future::join_all(checks).await;

        let mut failures = 0;
        for (name, url, result) in &results {
            match result {
                Ok(info) => println!("OK   {name}: {url} ({info})"),
                Err(e) => {
                    failures += 1;
                    println!("FAIL {name}: {url}: {e:#}");
                }
            }
        }
        assert!(results.len() > 30, "only {} channels", results.len());
        assert_eq!(failures, 0);
    }

    async fn decode_start(url: &str) -> Result<String> {
        let (mut response, _) =
            GaplessPlayer::connect_with_retry(&reqwest::Client::new(), url).await?;
        let mut data = Vec::new();
        while data.len() < 100_000 {
            let chunk = tokio::time::timeout(Duration::from_secs(10), response.chunk()).await??;
            data.extend_from_slice(&chunk.context("Stream ended")?);
        }
        let source = SymphoniaSource::new(Box::new(std::io::Cursor::new(data)))?;
        let (rate, channels) = (source.sample_rate, source.channels);
        let samples: Vec<i16> = source.collect();
        let seconds = samples.len() as f32 / rate as f32 / channels as f32;
        let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        anyhow::ensure!(seconds > 1.0, "only {seconds:.1}s decoded");
        Ok(format!("{rate} Hz, {seconds:.1}s, peak {peak}"))
    }
}
