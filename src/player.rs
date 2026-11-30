use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};

use crate::client::{NetworkBlocked, YtMusic};
use crate::context::{Client, random_string};
use crate::models::{AudioFormat, VideoFormat};
use crate::stream::AudioStream;

const CHUNK: u64 = 1024 * 1024;
const PARALLEL: usize = 4;
const MAX_STREAM_BYTES: u64 = 256 * 1024 * 1024;
/// The highest frame rate `tallest_under` prefers when a height comes at more than one.
const SMOOTH_FPS: u32 = 30;

#[derive(Clone, Copy, Debug)]
pub struct SignInRequired;

impl std::fmt::Display for SignInRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("youtube only serves this track to a signed-in listener")
    }
}

impl std::error::Error for SignInRequired {}

/// The streams only a Premium account is offered: 256 kbps AAC and Opus.
const PREMIUM: [u32; 2] = [141, 774];

/// What an embed page hands its player: the host flags and the visitor they were issued to.
struct EmbedPage {
    flags: String,
    visitor: String,
}

/// Which of a client's deciphered streams to take.
#[derive(Clone, Copy, Debug)]
enum Choice {
    /// Exactly this itag, as when a stream already playing needs a fresh url.
    Itag(u32),
    /// The best of the [`PREMIUM`] streams, and none when the account is offered none.
    Premium,
    /// The best stream at or below this many bits per second, as [`choose`] picks it.
    Within(Option<u32>),
}

#[derive(Clone, Debug)]
pub struct Playability {
    pub status: String,
    pub reason: Option<String>,
}

impl Playability {
    pub fn ok(&self) -> bool {
        self.status == "OK"
    }

    /// Whether signing in (or joining the channel, for members-only videos) would make the
    /// video playable.
    pub fn gated(&self) -> bool {
        let members = self.status == "UNPLAYABLE"
            && self.reason.as_deref().is_some_and(|reason| {
                let reason = reason.to_lowercase();
                reason.contains("members-only") || reason.contains("join this channel")
            });
        self.status == "LOGIN_REQUIRED" || members
    }
}

impl YtMusic {
    pub async fn player_response(&self, video_id: &str, client: Client) -> Result<Value> {
        let payload = json!({
            "videoId": video_id,
            "racyCheckOk": true,
            "contentCheckOk": true,
            "cpn": random_string(16),
            "playbackContext": {
                "contentPlaybackContext": {
                    "vis": 0,
                    "splay": false,
                    "lactMilliseconds": "-1",
                }
            },
        });
        self.execute_with("player", client, payload, !self.is_cookie_auth())
            .await
    }

    /// The proof-of-origin token the signed-in client puts on the stream url of `video_id`,
    /// bound as [`stream_binding`](YtMusic::stream_binding) says. Empty when the binding cannot
    /// be worked out, since a token for the wrong identity is worse than none.
    async fn po_token(&self, video_id: &str) -> String {
        let Some(binding) = self.stream_binding(video_id).await else {
            log::warn!("potoken: no session binding, the stream goes out without a token");
            return String::new();
        };
        self.po_tokens.token(&binding).await
    }

    /// The stream to play `video_id` from.
    ///
    /// The guest client is asked first because its urls need no deciphering, then the embedded
    /// player, which YouTube serves without a proof-of-origin token. Each url is checked before a
    /// track commits to it: a player response can name a stream the host then refuses, which is
    /// what an address YouTube has flagged looks like. The signed-in client comes last, since its
    /// url needs a minted token and minting opens a browser page.
    pub async fn best_audio(&self, video_id: &str) -> Result<AudioFormat> {
        let mut refusals = Vec::new();
        let mut blocked = false;
        for client in [Client::VisionOs, Client::Embedded] {
            let found = match client {
                Client::VisionOs => self.guest_audio(video_id, None).await,
                _ => self.embedded_audio(video_id, Choice::Within(None)).await,
            };
            match found {
                Ok(format) => match self.serves(&format).await {
                    true => return Ok(format),
                    false => {
                        refusals.push(format!("the stream host refused the {} url", client.name()))
                    }
                },
                Err(error) => {
                    blocked |= error.is::<NetworkBlocked>();
                    refusals.push(format!("{error:#}"));
                }
            }
        }
        let refused = refusals.join(", ");
        log::debug!("player: the tokenless streams for {video_id} failed ({refused})");
        self.signed_audio(video_id, Choice::Within(None))
            .await
            .map_err(|error| exhausted(error, blocked, &refused))
    }

    /// The best stream to play `video_id` from, already arriving, chosen as
    /// [`open_audio_within`](Self::open_audio_within) chooses with no ceiling.
    ///
    /// Unlike [`best_audio`](Self::best_audio), the first range of the body is what checks the
    /// url rather than a probe of its own, so a track that plays costs no round trip beyond the
    /// download. The stream holds the client weakly, so a url the host stops serving partway
    /// through can be renewed.
    pub async fn open_audio(
        self: &Arc<Self>,
        video_id: &str,
    ) -> Result<(AudioFormat, AudioStream)> {
        self.open_audio_within(video_id, None).await
    }

    /// The stream to play `video_id` from, already arriving, at no more than `ceiling` bits
    /// per second. A track whose every stream is above the ceiling plays its lowest one.
    ///
    /// `None` takes the best there is. For a signed-in session that first asks the signed-in
    /// client for a Premium stream, the 256 kbps one only it offers. Then come the guest client
    /// and the embedded player, which need no proof-of-origin token, and the signed-in client
    /// with a minted token last.
    pub async fn open_audio_within(
        self: &Arc<Self>,
        video_id: &str,
        ceiling: Option<u32>,
    ) -> Result<(AudioFormat, AudioStream)> {
        if ceiling.is_none() && self.is_cookie_auth() {
            match self.open_signed(video_id, Choice::Premium).await {
                Ok(opened) => return Ok(opened),
                Err(error) => {
                    log::debug!("player: no premium stream for {video_id} ({error:#})")
                }
            }
        }
        let mut refusals = Vec::new();
        let mut blocked = false;
        for client in [Client::VisionOs, Client::Embedded] {
            let found = match client {
                Client::VisionOs => self.guest_audio(video_id, ceiling).await,
                _ => self.embedded_audio(video_id, Choice::Within(ceiling)).await,
            };
            let opened = match found {
                Ok(format) => self.open_format(video_id, format, client).await,
                Err(error) => Err(error),
            };
            match opened {
                Ok(opened) => return Ok(opened),
                Err(error) => {
                    log::debug!(
                        "player: the {} stream for {video_id} failed ({error:#})",
                        client.name()
                    );
                    blocked |= error.is::<NetworkBlocked>();
                    refusals.push(format!("{error:#}"));
                }
            }
        }
        let refused = refusals.join(", ");
        self.open_signed(video_id, Choice::Within(ceiling))
            .await
            .map_err(|error| exhausted(error, blocked, &refused))
    }

    /// The signed-in client's stream for `video_id` as `choice` picks it, already arriving.
    async fn open_signed(
        self: &Arc<Self>,
        video_id: &str,
        choice: Choice,
    ) -> Result<(AudioFormat, AudioStream)> {
        let format = self.signed_audio(video_id, choice).await?;
        self.open_format(video_id, format, Client::Music).await
    }

    /// Starts the body of `format`, which `client` handed out, and lets it renew through the
    /// same client.
    async fn open_format(
        self: &Arc<Self>,
        video_id: &str,
        format: AudioFormat,
        client: Client,
    ) -> Result<(AudioFormat, AudioStream)> {
        let stream = AudioStream::open(self.http.clone(), &format)
            .await
            .with_context(|| format!("itag {} is not being served", format.itag))?;
        let stream = stream.renewing(self, video_id, format.itag, client);
        Ok((format, stream))
    }

    /// A fresh url for the `itag` stream of `video_id`, for a stream the host stopped serving
    /// partway through.
    ///
    /// A stream from the embedded player asks it again, since its urls need no token. Any other
    /// stream was most likely refused for its cold start token after its first megabyte, so it
    /// waits for a minted token and asks the signed-in client. It fails when no token arrives in
    /// time or the player no longer offers that itag, since a different file cannot carry on
    /// from the same byte.
    pub(crate) async fn renewed_audio(
        &self,
        video_id: &str,
        itag: u32,
        from: Client,
    ) -> Result<AudioFormat> {
        if from == Client::Embedded {
            return self.embedded_audio(video_id, Choice::Itag(itag)).await;
        }
        let binding = self
            .stream_binding(video_id)
            .await
            .context("no session binding to mint a token for")?;
        let token = self
            .po_tokens
            .await_minted(&binding)
            .await
            .context("no proof-of-origin token was minted in time")?;
        let (chosen, solver) = self.signed_streams(video_id, Choice::Itag(itag)).await?;
        signed(chosen, &solver, &token).await
    }

    /// Whether the stream host will serve this url, asked with the smallest range there is.
    async fn serves(&self, format: &AudioFormat) -> bool {
        match range(&self.http, &format.url, format.user_agent, 0, 0).await {
            Ok(_) => true,
            Err(error) => {
                log::debug!(
                    "player: itag {} is not being served: {error:#}",
                    format.itag
                );
                false
            }
        }
    }

    pub async fn load_audio(&self, video_id: &str) -> Result<(AudioFormat, Vec<u8>)> {
        let started = std::time::Instant::now();
        let format = self.best_audio(video_id).await?;
        let data = self.download(&format).await?;
        log::debug!(
            "player: {video_id} loaded, {} in {:?}",
            describe(&format, data.len()),
            started.elapsed()
        );
        Ok((format, data))
    }

    async fn guest_audio(&self, video_id: &str, ceiling: Option<u32>) -> Result<AudioFormat> {
        let response = self.guest_player(video_id).await?;
        let audio: Vec<AudioFormat> = playable(&response, video_id)?
            .iter()
            .filter_map(|format| audio_format(format, Client::VisionOs))
            .collect();
        log::debug!(
            "player: {} offers {video_id} as {}",
            Client::VisionOs.name(),
            offered(audio.iter().map(|format| (format.itag, format.bitrate)))
        );
        choose(audio, ceiling, |format| (&format.mime, format.bitrate))
            .with_context(|| format!("no direct audio stream for {video_id}"))
    }

    /// The embedded player's stream for `video_id`, asked as a guest. Its urls go out without a
    /// proof-of-origin token, which YouTube does not ask of this client.
    async fn embedded_audio(&self, video_id: &str, choice: Choice) -> Result<AudioFormat> {
        let (chosen, solver) = self
            .ciphered_streams(video_id, Client::Embedded, choice)
            .await?;
        let url = decipher(&solver, &chosen).await?;
        Ok(chosen.into_format(url, Client::Embedded))
    }

    /// The signed-in client's stream for `video_id` as `choice` picks it. A Premium stream goes
    /// out on a cold start token without asking the minter, because YouTube does not hold
    /// Premium streams to a proof-of-origin token, and a renewal mints one if it turns out to.
    /// Any other stream asks the minter for the token its url needs.
    async fn signed_audio(&self, video_id: &str, choice: Choice) -> Result<AudioFormat> {
        let (chosen, solver) = self.signed_streams(video_id, choice).await?;
        let token = match PREMIUM.contains(&chosen.itag) {
            true => self
                .stream_binding(video_id)
                .await
                .map(|binding| crate::potoken::cold_start(&binding))
                .unwrap_or_default(),
            false => self.po_token(video_id).await,
        };
        signed(chosen, &solver, &token).await
    }

    /// The signed-in client's stream for `video_id`, chosen as `choice` says, and the solver
    /// that deciphers it.
    async fn signed_streams(
        &self,
        video_id: &str,
        choice: Choice,
    ) -> Result<(Ciphered, Arc<crate::deobf::Solver>)> {
        self.ciphered_streams(video_id, Client::Music, choice).await
    }

    /// Asks `client` for the streams of `video_id` and picks one as `choice` says. The signed-in
    /// client is asked with the session's cookies and the embedded player as a guest. Neither
    /// player request carries a token, as yt-dlp sends none for either client.
    async fn ciphered_streams(
        &self,
        video_id: &str,
        client: Client,
        choice: Choice,
    ) -> Result<(Ciphered, Arc<crate::deobf::Solver>)> {
        let solver = match choice {
            Choice::Premium => self.solver_soon().await?,
            Choice::Itag(_) | Choice::Within(_) => self.solver().await?,
        };
        log::debug!(
            "player: asking {} for {video_id}, player {} sts {}",
            client.name(),
            solver.id(),
            solver.sts()
        );
        let mut payload = json!({
            "videoId": video_id,
            "contentCheckOk": true,
            "racyCheckOk": true,
            "cpn": random_string(16),
            "playbackContext": {
                "contentPlaybackContext": {
                    "html5Preference": "HTML5_PREF_WANTS",
                    "signatureTimestamp": solver.sts(),
                }
            },
        });
        let mut visitor = None;
        if client == Client::Embedded {
            match self.embed_page(video_id).await {
                Ok(page) => {
                    payload["playbackContext"]["contentPlaybackContext"]["encryptedHostFlags"] =
                        json!(page.flags);
                    visitor = Some(page.visitor);
                }
                Err(error) => log::debug!("player: no host flags for {video_id}: {error:#}"),
            }
        }
        let signed_in = client == Client::Music;
        let response = self
            .execute_visiting("player", client, payload, signed_in, visitor.as_deref())
            .await?;
        let audio: Vec<Ciphered> = playable(&response, video_id)?
            .iter()
            .filter_map(|format| ciphered(format, is_audio))
            .collect();
        log::debug!(
            "player: {} offers {video_id} as {}",
            client.name(),
            offered(audio.iter().map(|format| (format.itag, format.bitrate)))
        );
        let chosen = match choice {
            Choice::Itag(itag) => audio
                .into_iter()
                .find(|format| format.itag == itag)
                .with_context(|| format!("itag {itag} is no longer offered for {video_id}"))?,
            Choice::Premium => {
                let premium = audio
                    .into_iter()
                    .filter(|format| PREMIUM.contains(&format.itag))
                    .collect();
                choose(premium, None, |format| (&format.mime, format.bitrate))
                    .with_context(|| format!("{} offers no premium stream", client.name()))?
            }
            Choice::Within(ceiling) => {
                choose(audio, ceiling, |format| (&format.mime, format.bitrate))
                    .with_context(|| format!("no addressable audio stream for {video_id}"))?
            }
        };
        Ok((chosen, solver))
    }

    /// The signed-in client's `player` response for `video_id`, with `token` on the request.
    /// `audio_only` false makes the client list its video streams too, which it leaves out by
    /// default.
    async fn signed_player(
        &self,
        video_id: &str,
        token: &str,
        solver: &crate::deobf::Solver,
        audio_only: bool,
    ) -> Result<Value> {
        log::debug!(
            "player: asking {} for {video_id}, player {} sts {}",
            Client::Music.name(),
            solver.id(),
            solver.sts()
        );
        let payload = json!({
            "videoId": video_id,
            "contentCheckOk": true,
            "racyCheckOk": true,
            "isAudioOnly": audio_only,
            "cpn": random_string(16),
            "serviceIntegrityDimensions": { "poToken": token },
            "playbackContext": {
                "contentPlaybackContext": {
                    "html5Preference": "HTML5_PREF_WANTS",
                    "signatureTimestamp": solver.sts(),
                }
            },
        });
        self.execute("player", Client::Music, payload).await
    }

    /// The H.264 video-only streams of `video_id`, lowest resolution first.
    ///
    /// The same order as [`open_audio`](Self::open_audio): the guest client first, whose urls
    /// need no deciphering, then the signed-in client with a proof-of-origin token. The guest
    /// answer counts only when it holds an `avc1` stream. Other codecs and audio are left out,
    /// so a caller can hand any entry to a decoder that only knows H.264.
    pub async fn video_formats(self: &Arc<Self>, video_id: &str) -> Result<Vec<VideoFormat>> {
        let refused = match self.guest_video(video_id).await {
            Ok(formats) => return Ok(formats),
            Err(error) => error,
        };
        log::debug!("player: the guest video for {video_id} failed ({refused:#})");
        self.signed_video(video_id)
            .await
            .with_context(|| format!("the guest video failed too ({refused:#})"))
    }

    /// The video-only stream of `video_id` to show, already arriving.
    ///
    /// The tallest H.264 format no taller than `max_height`, or the lowest one when every format
    /// is taller. The order is that of [`open_audio`](Self::open_audio): the guest client first,
    /// checked by its first range, then the signed-in client. The stream renews its url by itag,
    /// and [`AudioStream::resumed`] restarts it at a seek target like audio.
    pub async fn open_video(
        self: &Arc<Self>,
        video_id: &str,
        max_height: u32,
    ) -> Result<(VideoFormat, AudioStream)> {
        let refused = match self.guest_video(video_id).await {
            Ok(formats) => match self.open_picked(video_id, &formats, max_height).await {
                Ok(opened) => return Ok(opened),
                Err(error) => error,
            },
            Err(error) => error,
        };
        log::debug!("player: the guest video for {video_id} failed ({refused:#})");
        let token = self.po_token(video_id).await;
        let formats = self
            .signed_videos(video_id, &token)
            .await
            .with_context(|| format!("the guest video failed too ({refused:#})"))?;
        self.open_picked(video_id, &formats, max_height).await
    }

    /// Opens the format of `formats` that [`tallest_under`] picks, renewing by its itag.
    async fn open_picked(
        self: &Arc<Self>,
        video_id: &str,
        formats: &[VideoFormat],
        max_height: u32,
    ) -> Result<(VideoFormat, AudioStream)> {
        let format = tallest_under(formats, max_height)
            .with_context(|| format!("no h264 stream for {video_id}"))?
            .clone();
        let stream = AudioStream::open_url(
            self.http.clone(),
            format.url.clone(),
            format.user_agent,
            format.content_length,
        )
        .await
        .with_context(|| format!("video itag {} is not being served", format.itag))?;
        let stream = stream.renewing_video(self, video_id, format.itag);
        Ok((format, stream))
    }

    /// A fresh url for the video `itag` of `video_id`, carrying a minted proof-of-origin token.
    ///
    /// The video counterpart of [`renewed_audio`](Self::renewed_audio), with the same waiting and
    /// the same failure when the player no longer offers that itag.
    pub(crate) async fn renewed_video(&self, video_id: &str, itag: u32) -> Result<VideoFormat> {
        let binding = self
            .stream_binding(video_id)
            .await
            .context("no session binding to mint a token for")?;
        let token = self
            .po_tokens
            .await_minted(&binding)
            .await
            .context("no proof-of-origin token was minted in time")?;
        let formats = self.signed_videos(video_id, &token).await?;
        renewal_format(&formats, itag)
            .cloned()
            .with_context(|| format!("itag {itag} is no longer offered for {video_id}"))
    }

    /// The `videoDetails.musicVideoType` of `video_id`, e.g. `MUSIC_VIDEO_TYPE_OMV`, read from
    /// a Music-client player response. `None` when the response does not carry one.
    pub async fn music_video_type(&self, video_id: &str) -> Result<Option<String>> {
        let response = self.player_response(video_id, Client::Music).await?;
        Ok(music_video_type_of(&response))
    }

    async fn guest_video(&self, video_id: &str) -> Result<Vec<VideoFormat>> {
        let response = self.guest_player(video_id).await?;
        let formats = playable(&response, video_id)?
            .iter()
            .filter_map(|format| video_format(format, Client::VisionOs))
            .collect();
        h264(formats).with_context(|| format!("no direct h264 stream for {video_id}"))
    }

    async fn signed_video(&self, video_id: &str) -> Result<Vec<VideoFormat>> {
        let token = self.po_token(video_id).await;
        self.signed_videos(video_id, &token).await
    }

    /// The signed-in client's H.264 streams for `video_id`, lowest first, with `token` on the
    /// request and on every url.
    async fn signed_videos(&self, video_id: &str, token: &str) -> Result<Vec<VideoFormat>> {
        let solver = self.solver().await?;
        let response = self.signed_player(video_id, token, &solver, false).await?;
        let mut formats = Vec::new();
        for raw in playable(&response, video_id)? {
            let Some(held) = ciphered(raw, is_video) else {
                continue;
            };
            let url = decipher(&solver, &held).await?;
            let url = with_pot(&url, token);
            if let Some(format) = video_parts(raw, url, Client::Music) {
                formats.push(format);
            }
        }
        h264(formats).with_context(|| format!("no addressable h264 stream for {video_id}"))
    }

    pub(crate) async fn guest_player(&self, video_id: &str) -> Result<Value> {
        let response = self.guest_request(video_id, None).await?;
        if playability(&response).status != "LOGIN_REQUIRED" {
            return Ok(response);
        }
        let Some(issued) = response
            .pointer("/responseContext/visitorData")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            return Ok(response);
        };
        log::debug!("player: the stream visitor was refused, priming a fresh one");
        self.adopt_visitor(issued.clone()).await;
        self.guest_request(video_id, Some(&issued)).await
    }

    /// What the embed page of `video_id` hands its player. YouTube refuses an embedded player
    /// request without the page's host flags as an unavailable video. The flags differ from page
    /// to page and only hold for the visitor the page was served to, so every track reads its own
    /// page, as yt-dlp does, and asks as that visitor.
    async fn embed_page(&self, video_id: &str) -> Result<EmbedPage> {
        let page = self
            .http
            .get(format!("https://www.youtube.com/embed/{video_id}?html5=1"))
            .header("User-Agent", Client::Embedded.user_agent())
            .header("Referer", crate::context::EMBED_URL)
            .send()
            .await
            .context("cannot reach the embed page")?
            .text()
            .await
            .context("cannot read the embed page")?;
        let read = |field: &str| -> Result<String> {
            regex_lite::Regex::new(&format!(r#""{field}"\s*:\s*"([^"]+)""#))?
                .captures(&page)
                .and_then(|found| found.get(1))
                .map(|found| found.as_str().to_string())
                .with_context(|| format!("the embed page carries no {field}"))
        };
        Ok(EmbedPage {
            flags: read("encryptedHostFlags")?,
            visitor: read("VISITOR_DATA")?,
        })
    }

    async fn guest_request(&self, video_id: &str, guest: Option<&str>) -> Result<Value> {
        let payload = json!({
            "videoId": video_id,
            "contentCheckOk": true,
            "racyCheckOk": true,
            "cpn": random_string(16),
            "playbackContext": {
                "contentPlaybackContext": { "html5Preference": "HTML5_PREF_WANTS" }
            },
        });
        self.execute_visiting("player", Client::VisionOs, payload, false, guest)
            .await
    }

    pub async fn download(&self, format: &AudioFormat) -> Result<Vec<u8>> {
        let Some(total) = format.content_length else {
            return self.download_serial(format).await;
        };
        let limit = std::sync::Arc::new(tokio::sync::Semaphore::new(PARALLEL));
        let mut tasks = tokio::task::JoinSet::new();
        let mut offset = 0u64;
        let mut index = 0usize;
        while offset < total {
            let end = (offset + CHUNK - 1).min(total - 1);
            let http = self.http.clone();
            let url = format.url.clone();
            let agent = format.user_agent;
            let limit = limit.clone();
            let start = offset;
            tasks.spawn(async move {
                let _permit = limit.acquire().await;
                (index, range(&http, &url, agent, start, end).await)
            });
            offset = end + 1;
            index += 1;
        }
        let mut parts: Vec<(usize, Vec<u8>)> = Vec::with_capacity(index);
        while let Some(joined) = tasks.join_next().await {
            let (index, chunk) = joined.context("download task did not finish")?;
            parts.push((index, chunk?));
        }
        parts.sort_by_key(|(index, _)| *index);
        let mut data = Vec::with_capacity(total as usize);
        for (_, chunk) in parts {
            data.extend_from_slice(&chunk);
        }
        Ok(data)
    }

    async fn download_serial(&self, format: &AudioFormat) -> Result<Vec<u8>> {
        let mut data = Vec::with_capacity((CHUNK * 2) as usize);
        let mut offset = 0u64;
        while offset < MAX_STREAM_BYTES {
            let end = offset + CHUNK - 1;
            let chunk = range(&self.http, &format.url, format.user_agent, offset, end).await?;
            let short = (chunk.len() as u64) < CHUNK;
            offset += chunk.len() as u64;
            data.extend_from_slice(&chunk);
            if short {
                break;
            }
        }
        Ok(data)
    }
}

async fn range(
    http: &reqwest::Client,
    url: &str,
    agent: &'static str,
    start: u64,
    end: u64,
) -> Result<Vec<u8>> {
    let response = crate::stream::request(http, url, agent, start, end).await?;
    let chunk = response.bytes().await.context("cannot read stream chunk")?;
    Ok(chunk.to_vec())
}

struct Ciphered {
    itag: u32,
    mime: String,
    codec: String,
    bitrate: u32,
    duration: Option<Duration>,
    content_length: Option<u64>,
    loudness_db: Option<f32>,
    url: String,
    signature: Option<(String, String)>,
}

impl Ciphered {
    /// The playable format once `url` is the deciphered url, fetched as `client` would.
    fn into_format(self, url: String, client: Client) -> AudioFormat {
        AudioFormat {
            itag: self.itag,
            url,
            mime: self.mime,
            codec: self.codec,
            bitrate: self.bitrate,
            duration: self.duration,
            content_length: self.content_length,
            loudness_db: self.loudness_db,
            user_agent: client.user_agent(),
        }
    }
}

/// The signed-in client's playable format for `chosen`, deciphered and with `token` on its url.
async fn signed(
    chosen: Ciphered,
    solver: &crate::deobf::Solver,
    token: &str,
) -> Result<AudioFormat> {
    let url = decipher(solver, &chosen).await?;
    Ok(chosen.into_format(with_pot(&url, token), Client::Music))
}

/// Reads a format that has to be deciphered before it plays, if `wanted` accepts its mime type.
fn ciphered(format: &Value, wanted: impl Fn(&str) -> bool) -> Option<Ciphered> {
    let mime = format.get("mimeType").and_then(Value::as_str)?;
    if !wanted(mime) {
        return None;
    }
    let (url, signature) = match format.get("signatureCipher").and_then(Value::as_str) {
        Some(cipher) => {
            let held = reqwest::Url::parse(&format!("https://cipher/?{cipher}")).ok()?;
            let url = param(&held, "url")?;
            let sig = param(&held, "s")?;
            let into = param(&held, "sp").unwrap_or_else(|| "signature".to_string());
            (url, Some((into, sig)))
        }
        None => (format.get("url").and_then(Value::as_str)?.to_string(), None),
    };
    let codec = mime
        .split_once("codecs=\"")
        .map(|(_, tail)| tail.trim_end_matches('"'))
        .unwrap_or_default();
    Some(Ciphered {
        itag: format.get("itag").and_then(Value::as_u64)? as u32,
        mime: mime.to_string(),
        codec: codec.to_string(),
        bitrate: format.get("bitrate").and_then(Value::as_u64).unwrap_or(0) as u32,
        duration: format
            .get("approxDurationMs")
            .and_then(Value::as_str)
            .and_then(|ms| ms.parse::<u64>().ok())
            .map(Duration::from_millis),
        content_length: format
            .get("contentLength")
            .and_then(Value::as_str)
            .and_then(|length| length.parse().ok()),
        loudness_db: format
            .get("loudnessDb")
            .and_then(Value::as_f64)
            .map(|db| db as f32),
        url,
        signature,
    })
}

async fn decipher(solver: &crate::deobf::Solver, format: &Ciphered) -> Result<String> {
    let mut url = reqwest::Url::parse(&format.url).context("the stream url does not parse")?;
    let throttle = param(&url, "n");
    let signature = format.signature.as_ref().map(|(_, sig)| sig.as_str());
    let started = std::time::Instant::now();
    let solved = solver.solve(signature, throttle.as_deref()).await?;
    log::debug!(
        "deobf: itag {} solved in {:?}, signature {} chars, n {} -> {}",
        format.itag,
        started.elapsed(),
        solved.sig.as_deref().map_or(0, str::len),
        throttle.as_deref().unwrap_or("none"),
        solved.n.as_deref().unwrap_or("none")
    );
    let mut changes: Vec<(&str, &str)> = Vec::with_capacity(2);
    if let Some((into, _)) = &format.signature {
        let sig = solved
            .sig
            .as_deref()
            .context("the solver returned no signature")?;
        changes.push((into.as_str(), sig));
    }
    if throttle.is_some() {
        let n = solved
            .n
            .as_deref()
            .context("the solver returned no n parameter")?;
        changes.push(("n", n));
    }
    set_params(&mut url, &changes);
    Ok(url.to_string())
}

/// Adds the proof-of-origin parameter the stream host asks for, leaving a url that already
/// carries one alone. An empty token, or a url that does not parse, is handed back untouched,
/// so a token can never be the reason a stream fails to load.
fn with_pot(url: &str, token: &str) -> String {
    if token.is_empty() {
        return url.to_string();
    }
    let Ok(mut parsed) = reqwest::Url::parse(url) else {
        log::warn!("potoken: the stream url does not parse, sending it without a token");
        return url.to_string();
    };
    set_params(&mut parsed, &[("pot", token)]);
    parsed.to_string()
}

fn param(url: &reqwest::Url, key: &str) -> Option<String> {
    url.query_pairs()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.into_owned())
}

fn set_params(url: &mut reqwest::Url, changes: &[(&str, &str)]) {
    let existing: Vec<(String, String)> = url
        .query_pairs()
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    let mut query = url.query_pairs_mut();
    query.clear();
    for (name, value) in &existing {
        match changes.iter().find(|(key, _)| key == name) {
            Some((_, replacement)) => query.append_pair(name, replacement),
            None => query.append_pair(name, value),
        };
    }
    for (key, value) in changes {
        if !existing.iter().any(|(name, _)| name == key) {
            query.append_pair(key, value);
        }
    }
    query.finish();
}

/// The error to report once the signed-in client failed `last` after the tokenless ones were
/// `refused`. When Google refused the network for any of them, the result is a
/// [`NetworkBlocked`], since that is the one cause the listener can act on.
fn exhausted(last: anyhow::Error, blocked: bool, refused: &str) -> anyhow::Error {
    let failed = format!("the tokenless streams failed too ({refused})");
    match blocked && !last.is::<NetworkBlocked>() {
        true => anyhow::Error::new(NetworkBlocked).context(format!("{last:#}, and {failed}")),
        false => last.context(failed),
    }
}

fn playable<'a>(response: &'a Value, video_id: &str) -> Result<&'a Vec<Value>> {
    let playability = playability(response);
    if !playability.ok() {
        let refused = format!(
            "{} is not playable: {} ({})",
            video_id,
            playability.status,
            playability.reason.as_deref().unwrap_or("no reason")
        );
        return match playability.gated() {
            true => Err(anyhow::Error::new(SignInRequired).context(refused)),
            false => Err(anyhow::anyhow!(refused)),
        };
    }
    match response
        .pointer("/streamingData/adaptiveFormats")
        .and_then(Value::as_array)
    {
        Some(formats) => Ok(formats),
        None => match response
            .pointer("/streamingData/serverAbrStreamingUrl")
            .is_some()
        {
            true => bail!("{video_id} is served over sabr only"),
            false => bail!("{video_id} offers no audio stream"),
        },
    }
}

fn describe(format: &AudioFormat, bytes: usize) -> String {
    format!(
        "itag {} {} {} kbps, {:.1} MiB",
        format.itag,
        format.codec,
        format.bitrate / 1000,
        bytes as f64 / (1024.0 * 1024.0)
    )
}

/// The stream to play out of `formats`, read through `key` as its mime type and bitrate. AAC
/// wins over every other codec when there is any. Among the candidates it takes the highest
/// bitrate at or below `ceiling`, or the lowest of them when all are above it, and simply the
/// highest when there is no ceiling.
fn choose<T>(formats: Vec<T>, ceiling: Option<u32>, key: impl Fn(&T) -> (&str, u32)) -> Option<T> {
    let aac = formats
        .iter()
        .any(|format| key(format).0.starts_with("audio/mp4"));
    let candidates = formats
        .into_iter()
        .filter(|format| !aac || key(format).0.starts_with("audio/mp4"));
    let (within, above): (Vec<T>, Vec<T>) =
        candidates.partition(|format| ceiling.is_none_or(|ceiling| key(format).1 <= ceiling));
    match within.is_empty() {
        true => above.into_iter().min_by_key(|format| key(format).1),
        false => within.into_iter().max_by_key(|format| key(format).1),
    }
}

/// The streams a player answer offered, as `itag@kbps` pairs for a log line.
fn offered(formats: impl Iterator<Item = (u32, u32)>) -> String {
    formats
        .map(|(itag, bitrate)| format!("{itag}@{}", bitrate / 1000))
        .collect::<Vec<_>>()
        .join(" ")
}

fn playability(response: &Value) -> Playability {
    let status = response
        .get("playabilityStatus")
        .cloned()
        .unwrap_or_default();
    Playability {
        status: status
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("UNKNOWN")
            .to_string(),
        reason: status
            .get("reason")
            .and_then(Value::as_str)
            .map(str::to_string),
    }
}

fn audio_format(format: &Value, client: Client) -> Option<AudioFormat> {
    let mime = format.get("mimeType").and_then(Value::as_str)?;
    if !mime.starts_with("audio/") {
        return None;
    }
    let url = format.get("url").and_then(Value::as_str)?;
    let codec = mime
        .split_once("codecs=\"")
        .map(|(_, tail)| tail.trim_end_matches('"'))
        .unwrap_or_default();
    Some(AudioFormat {
        itag: format.get("itag").and_then(Value::as_u64)? as u32,
        url: url.to_string(),
        mime: mime.to_string(),
        codec: codec.to_string(),
        bitrate: format.get("bitrate").and_then(Value::as_u64).unwrap_or(0) as u32,
        duration: format
            .get("approxDurationMs")
            .and_then(Value::as_str)
            .and_then(|ms| ms.parse::<u64>().ok())
            .map(Duration::from_millis),
        content_length: format
            .get("contentLength")
            .and_then(Value::as_str)
            .and_then(|length| length.parse().ok()),
        loudness_db: format
            .get("loudnessDb")
            .and_then(Value::as_f64)
            .map(|db| db as f32),
        user_agent: client.user_agent(),
    })
}

fn is_audio(mime: &str) -> bool {
    mime.starts_with("audio/")
}

fn is_video(mime: &str) -> bool {
    mime.starts_with("video/")
}

/// Keeps the `avc1` formats and sorts them by height, lowest first. `None` when none are left.
fn h264(mut formats: Vec<VideoFormat>) -> Option<Vec<VideoFormat>> {
    formats.retain(|format| format.codecs.starts_with("avc1"));
    formats.sort_by_key(|format| format.height);
    (!formats.is_empty()).then_some(formats)
}

/// The tallest of `formats` no taller than `max_height`, or the lowest one when all are taller.
/// Of one height it takes a format of at most `SMOOTH_FPS` when there is one: YouTube often
/// offers 1080p at both 30 and 60 fps, and 60 doubles the decoding for little to see.
fn tallest_under(formats: &[VideoFormat], max_height: u32) -> Option<&VideoFormat> {
    let smooth = |format: &VideoFormat| format.fps <= SMOOTH_FPS;
    formats
        .iter()
        .filter(|format| format.height <= max_height)
        .max_by_key(|format| (format.height, smooth(format)))
        .or_else(|| {
            formats
                .iter()
                .min_by_key(|format| (format.height, !smooth(format)))
        })
}

/// The entry of `formats` with this `itag`, the only file a renewed url may point at.
fn renewal_format(formats: &[VideoFormat], itag: u32) -> Option<&VideoFormat> {
    formats.iter().find(|format| format.itag == itag)
}

/// `videoDetails.musicVideoType` of a player response.
fn music_video_type_of(response: &Value) -> Option<String> {
    response
        .pointer("/videoDetails/musicVideoType")
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// Whether a `musicVideoType` is a video worth showing: an official music video or user
/// generated content. Audio tracks (`ATV`) and anything unknown are not.
pub fn is_music_video(kind: &str) -> bool {
    matches!(kind, "MUSIC_VIDEO_TYPE_OMV" | "MUSIC_VIDEO_TYPE_UGC")
}

/// A `{ "start": "0", "end": "741" }` byte range as the player response spells it, with the
/// numbers as strings. The end is inclusive there and exclusive in the result.
fn byte_range(format: &Value, key: &str) -> Option<Range<u64>> {
    let range = format.get(key)?;
    let bound = |name: &str| range.get(name)?.as_str()?.parse::<u64>().ok();
    Some(bound("start")?..bound("end")?.checked_add(1)?)
}

/// A video-only stream with a direct url, or `None` for audio, a ciphered url or a missing field.
fn video_format(format: &Value, client: Client) -> Option<VideoFormat> {
    let mime = format.get("mimeType").and_then(Value::as_str)?;
    if !is_video(mime) {
        return None;
    }
    let url = format.get("url").and_then(Value::as_str)?;
    video_parts(format, url.to_string(), client)
}

/// The video fields of `format` around a `url` that is already playable.
fn video_parts(format: &Value, url: String, client: Client) -> Option<VideoFormat> {
    let mime = format.get("mimeType").and_then(Value::as_str)?;
    let number = |key: &str| format.get(key).and_then(Value::as_u64).unwrap_or(0) as u32;
    let codecs = mime
        .split_once("codecs=\"")
        .map(|(_, tail)| tail.trim_end_matches('"'))
        .unwrap_or_default();
    Some(VideoFormat {
        itag: format.get("itag").and_then(Value::as_u64)? as u32,
        url,
        mime: mime.to_string(),
        codecs: codecs.to_string(),
        width: number("width"),
        height: number("height"),
        fps: number("fps"),
        bitrate: number("bitrate"),
        content_length: format
            .get("contentLength")
            .and_then(Value::as_str)
            .and_then(|length| length.parse().ok()),
        init_range: byte_range(format, "initRange"),
        index_range: byte_range(format, "indexRange"),
        duration: format
            .get("approxDurationMs")
            .and_then(Value::as_str)
            .and_then(|ms| ms.parse::<u64>().ok())
            .map(Duration::from_millis),
        user_agent: client.user_agent(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::scrub;

    #[test]
    fn skips_ciphered_formats() {
        let format = json!({
            "itag": 140,
            "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
            "signatureCipher": "s=abc&sp=sig&url=https%3A%2F%2Fx",
            "bitrate": 130000,
        });
        assert!(audio_format(&format, Client::VisionOs).is_none());
    }

    #[test]
    fn parses_direct_format() {
        let format = json!({
            "itag": 140,
            "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
            "url": "https://example.com/stream",
            "bitrate": 130000,
            "contentLength": "3200000",
            "approxDurationMs": "185000",
            "loudnessDb": -4.5,
        });
        let parsed = audio_format(&format, Client::VisionOs).unwrap();
        assert_eq!(parsed.itag, 140);
        assert_eq!(parsed.codec, "mp4a.40.2");
        assert_eq!(parsed.duration, Some(Duration::from_secs(185)));
        assert_eq!(parsed.content_length, Some(3_200_000));
    }

    #[test]
    fn prefers_aac() {
        let formats = vec![
            AudioFormat {
                itag: 251,
                url: "opus".into(),
                mime: "audio/webm; codecs=\"opus\"".into(),
                codec: "opus".into(),
                bitrate: 160_000,
                duration: None,
                content_length: None,
                loudness_db: None,
                user_agent: "",
            },
            AudioFormat {
                itag: 140,
                url: "aac".into(),
                mime: "audio/mp4; codecs=\"mp4a.40.2\"".into(),
                codec: "mp4a.40.2".into(),
                bitrate: 130_000,
                duration: None,
                content_length: None,
                loudness_db: None,
                user_agent: "",
            },
        ];
        assert_eq!(
            choose(formats, None, |format| (&format.mime, format.bitrate))
                .unwrap()
                .itag,
            140
        );
    }

    /// The guest `player` response recorded by `record_player_fixture`.
    fn fixture() -> Vec<Value> {
        let response: Value =
            serde_json::from_str(include_str!("../tests/fixtures/web/player_web.json")).unwrap();
        response
            .pointer("/streamingData/adaptiveFormats")
            .and_then(Value::as_array)
            .unwrap()
            .clone()
    }

    #[test]
    fn h264_video_formats_parse_with_size_and_ranges() {
        let formats: Vec<VideoFormat> = fixture()
            .iter()
            .filter_map(|format| video_format(format, Client::VisionOs))
            .filter(|format| format.codecs.starts_with("avc1"))
            .collect();
        assert!(formats.len() >= 5, "got {}", formats.len());
        for format in &formats {
            assert!(format.mime.starts_with("video/mp4"), "{}", format.mime);
            assert!(format.codecs.starts_with("avc1"));
            assert!(!format.mime.starts_with("audio/"));
        }
        let full = formats.iter().find(|format| format.height == 1080).unwrap();
        assert_eq!(full.itag, 137);
        assert_eq!(full.init_range, Some(0..742));
        assert_eq!(full.index_range, Some(742..1230));
        assert!(full.width > full.height);
        assert!(full.fps > 0);
    }

    #[test]
    fn audio_formats_are_unchanged_by_the_generic_filter() {
        let itags: Vec<u32> = fixture()
            .iter()
            .filter_map(|format| audio_format(format, Client::VisionOs))
            .map(|format| format.itag)
            .collect();
        assert_eq!(itags, [139, 140, 249, 250, 251]);
        let kept: Vec<u32> = fixture()
            .iter()
            .filter_map(|format| ciphered(format, |mime| mime.starts_with("audio/")))
            .map(|format| format.itag)
            .collect();
        assert_eq!(kept, itags);
    }

    /// Records the guest `player` response into the fixture the format tests read. The WEB
    /// client answers a guest `UNPLAYABLE` without a proof-of-origin token, so this asks the
    /// client the crate already uses for guest streams. Live and read-only, so it is ignored
    /// and run by exact name.
    #[tokio::test]
    #[ignore]
    async fn record_player_fixture() {
        let api = YtMusic::anonymous();
        let mut response = api.guest_player("dQw4w9WgXcQ").await.unwrap();
        scrub(&mut response);
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/web/player_web.json"
        );
        std::fs::create_dir_all(std::path::Path::new(path).parent().unwrap()).unwrap();
        std::fs::write(path, serde_json::to_string_pretty(&response).unwrap()).unwrap();
    }

    /// The H.264 formats of the recorded guest response, lowest first.
    fn video_fixture() -> Vec<VideoFormat> {
        let formats = fixture()
            .iter()
            .filter_map(|format| video_format(format, Client::VisionOs))
            .collect();
        h264(formats).unwrap()
    }

    #[test]
    fn open_video_picks_the_tallest_format_under_the_cap() {
        let formats = video_fixture();
        assert_eq!(tallest_under(&formats, 480).unwrap().height, 480);
        assert_eq!(tallest_under(&formats, 1080).unwrap().height, 1080);
        assert_eq!(
            tallest_under(&formats, 100).unwrap().height,
            formats[0].height
        );
        assert!(tallest_under(&[], 480).is_none());
    }

    /// A copy of `format` at `height` and `fps` under its own `itag`.
    fn variant(format: &VideoFormat, itag: u32, height: u32, fps: u32) -> VideoFormat {
        VideoFormat {
            itag,
            height,
            fps,
            ..format.clone()
        }
    }

    #[test]
    fn open_video_prefers_30_fps_over_60_at_one_height() {
        let base = &video_fixture()[0];
        let both = [
            variant(base, 136, 720, 30),
            variant(base, 299, 1080, 60),
            variant(base, 137, 1080, 30),
        ];
        assert_eq!(tallest_under(&both, 1080).unwrap().itag, 137);
        let reversed = [both[2].clone(), both[1].clone()];
        assert_eq!(tallest_under(&reversed, 1080).unwrap().itag, 137);
        // a taller format still wins over a smoother shorter one
        let only_60 = [variant(base, 136, 720, 30), variant(base, 299, 1080, 60)];
        assert_eq!(tallest_under(&only_60, 1080).unwrap().itag, 299);
        // and when every format is taller than the cap, the lowest prefers 30 fps too
        assert_eq!(tallest_under(&both[1..], 480).unwrap().itag, 137);
    }

    #[test]
    fn a_refused_video_stream_renews_by_its_itag() {
        let formats = video_fixture();
        let wanted = formats[2].itag;
        assert_eq!(renewal_format(&formats, wanted).unwrap().itag, wanted);
        assert!(renewal_format(&formats, 1).is_none());
    }

    #[test]
    fn music_video_types_classify() {
        assert!(is_music_video("MUSIC_VIDEO_TYPE_OMV"));
        assert!(is_music_video("MUSIC_VIDEO_TYPE_UGC"));
        assert!(!is_music_video("MUSIC_VIDEO_TYPE_ATV"));
        assert!(!is_music_video(""));
    }

    #[test]
    fn the_music_video_type_is_read_from_a_player_response() {
        let response: Value =
            serde_json::from_str(include_str!("../tests/fixtures/web/player_music_omv.json"))
                .unwrap();
        let kind = music_video_type_of(&response);
        assert_eq!(kind.as_deref(), Some("MUSIC_VIDEO_TYPE_OMV"));
        assert!(is_music_video(kind.as_deref().unwrap()));
        assert_eq!(music_video_type_of(&json!({})), None);
    }

    /// Records the guest Music-client `player` response of an official music video into the
    /// fixture the music video type test reads. Live and read-only, so it is ignored and run by
    /// exact name.
    #[tokio::test]
    #[ignore]
    async fn record_music_player_fixture() {
        let api = YtMusic::anonymous();
        let mut response = api
            .player_response("dQw4w9WgXcQ", Client::Music)
            .await
            .unwrap();
        scrub(&mut response);
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/web/player_music_omv.json"
        );
        std::fs::write(path, serde_json::to_string_pretty(&response).unwrap()).unwrap();
    }

    #[test]
    fn an_unplayable_response_reports_sign_in_or_unavailable() {
        let status = |value: Value| json!({ "playabilityStatus": value });
        let login = status(json!({"status": "LOGIN_REQUIRED", "reason": "Sign in to confirm"}));
        let members = status(json!({
            "status": "UNPLAYABLE",
            "reason": "Join this channel to get access to members-only content like this video"
        }));
        let removed = status(json!({"status": "ERROR", "reason": "Video unavailable"}));
        for response in [&login, &members] {
            let error = playable(response, "abc").unwrap_err();
            assert!(error.is::<SignInRequired>(), "{error:#}");
        }
        let error = playable(&removed, "abc").unwrap_err();
        assert!(!error.is::<SignInRequired>());
        assert!(format!("{error:#}").contains("Video unavailable"));
    }
}
