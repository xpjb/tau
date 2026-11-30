//! Direct resumable downloads and uploads over independent QUIC streams.
use super::{Event, files::ActivePeer, mailbox::EventSender};
use crate::store::LocalFile;
use anyhow::{Context, Result, bail, ensure};
use sha2::Digest;
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tau_net::{
    MAX_PROMPT_CHARS, TransferStatus,
    sync::{BlobHeader, BlobRequest, BlobTarget, CHUNK_BYTES, StreamKind, UploadSpec, UploadStatus},
};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    sync::watch,
};

#[derive(Debug)]
pub(crate) struct InvalidAttachment;
impl std::fmt::Display for InvalidAttachment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Attachment needs attention")
    }
}
impl std::error::Error for InvalidAttachment {}

pub(super) async fn run_download(
    ready: watch::Receiver<Option<ActivePeer>>,
    events: EventSender,
    key: String,
    session: String,
    entry: String,
    target: PathBuf,
    limit: u64,
    mut cancel: watch::Receiver<bool>,
) {
    let mut status = TransferStatus { transferred: 0, total: 0, network_bytes: 0, done: false, failure: None };
    let result = tokio::select! {
        res = fetch_attachment(ready, &events, &key, &session, &entry, &target, limit, &mut status) => res,
        _ = async { while !*cancel.borrow() { if cancel.changed().await.is_err() { break; } } } => Err(anyhow::anyhow!("Download cancelled")),
    };
    status.done = true;
    status.failure = result.err().map(|e| e.to_string());
    events.send(Event::Download { key, path: target, status });
}

async fn fetch_attachment(
    mut ready: watch::Receiver<Option<ActivePeer>>,
    events: &EventSender,
    key: &str,
    session: &str,
    entry: &str,
    target: &Path,
    limit: u64,
    status: &mut TransferStatus,
) -> Result<()> {
    let parent = target.parent().context("Download path has no parent")?;
    tokio::fs::create_dir_all(parent).await?;
    let temp = tempfile::NamedTempFile::new_in(parent)?;
    let mut file = tokio::fs::File::from_std(temp.reopen()?);
    let mut offset = 0u64;
    let mut expected_sha: Option<String> = None;
    let mut total_bytes = 0u64;
    let mut failures = 0u32;
    let mut delay = 100u64;

    loop {
        let peer = loop {
            if let Some(p) = ready.borrow().clone() { break p; }
            ready.changed().await.context("Network stopped")?;
        };
        let before = offset;
        let attempt = async {
            let mut stream = peer.conn.open(StreamKind::Blob).await?;
            stream.send_json(&BlobRequest {
                target: BlobTarget::Attachment { session_id: session.into(), entry_id: entry.into() },
                offset,
                limit,
            }).await?;
            stream.finish()?;
            match stream.recv_json::<BlobHeader>().await?.context("Empty blob header")? {
                BlobHeader::Error { message } => bail!("{message}"),
                BlobHeader::Ok { total_bytes: total, sha256, .. } => {
                    ensure!(total <= limit, "Attachment exceeds download limit");
                    total_bytes = total;
                    expected_sha = sha256;
                    status.total = total;
                }
            }
            let mut buf = vec![0u8; CHUNK_BYTES];
            let mut reported = Instant::now() - Duration::from_secs(1);
            while offset < total_bytes {
                let n = stream.read(&mut buf).await?;
                if n == 0 { return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "Attachment stream ended early").into()); }
                file.write_all(&buf[..n]).await?;
                offset += n as u64;
                status.transferred = offset;
                status.network_bytes += n as u64;
                if reported.elapsed() >= Duration::from_millis(100) {
                    events.send(Event::Download { key: key.into(), path: target.into(), status: status.clone() });
                    reported = Instant::now();
                }
            }
            Ok::<_, anyhow::Error>(())
        }.await;
        match attempt {
            Ok(()) => break,
            Err(err) if tau_net::quic::is_connection_error(&err) && failures < 8 => {
                if offset > before { failures = 0; delay = 100; }
                failures += 1;
                tokio::time::sleep(Duration::from_millis(delay)).await;
                delay = (delay * 2).min(1000);
            }
            Err(err) => return Err(err),
        }
    }

    file.flush().await?;
    if let Some(expected) = expected_sha {
        file.seek(std::io::SeekFrom::Start(0)).await?;
        let mut hasher = sha2::Sha256::new();
        let mut buf = vec![0u8; CHUNK_BYTES];
        loop {
            let n = file.read(&mut buf).await?;
            if n == 0 { break; }
            hasher.update(&buf[..n]);
        }
        let actual = format!("{:x}", hasher.finalize());
        ensure!(actual == expected, "Downloaded file failed SHA-256 verification");
    }
    drop(file);
    let target_owned = target.to_owned();
    tokio::task::spawn_blocking(move || -> Result<()> {
        if let Some(root) = target_owned
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
            .filter(|p| p.file_name().is_some_and(|n| n == "downloads"))
        {
            crate::disk::collect_downloads(root, &target_owned, total_bytes, limit)?;
        }
        temp.persist(&target_owned)?;
        Ok(())
    })
    .await??;
    Ok(())
}

pub(super) async fn run_upload(
    mut ready: watch::Receiver<Option<ActivePeer>>,
    session: String,
    mut text: String,
    files: Vec<LocalFile>,
) -> Result<String> {
    if text.trim().is_empty() { text = "Please inspect the attached files.".into(); }
    if !files.is_empty() { text.push_str("\n\nAttached files are available at:\n"); }
    for file in files {
        let (mut source, before, hash) = async {
            let mut source = tokio::fs::File::open(&file.path).await?;
            let before = source.metadata().await?;
            ensure!(before.is_file() && before.len() == file.size && file.size <= tau_net::MAX_UPLOAD_BYTES as u64,
                "Attachment changed or exceeds 50 MB");
            let mut hasher = blake3::Hasher::new();
            let mut buffer = vec![0u8; CHUNK_BYTES];
            loop {
                let n = source.read(&mut buffer).await?;
                if n == 0 { break; }
                hasher.update(&buffer[..n]);
            }
            ensure!(source.metadata().await?.modified()? == before.modified()?, "Attachment changed while hashing");
            let hash = hasher.finalize().to_hex().to_string();
            ensure!(file.hash.as_ref().is_none_or(|expected| expected == &hash), "Local attachment failed integrity verification");
            Ok::<_, anyhow::Error>((source, before, hash))
        }.await.context(InvalidAttachment)?;

        let spec = UploadSpec {
            id: blake3::hash(format!("file\0{session}\0{}", file.id).as_bytes()).to_hex().to_string(),
            session_id: session.clone(),
            file_name: file.name.clone(),
            length: file.size,
            hash,
        };
        let mut published = None;
        for attempt in 0..4u32 {
            let peer = loop {
                if let Some(p) = ready.borrow().clone() { break p; }
                ready.changed().await.context("Network stopped")?;
            };
            let res = async {
                let mut stream = peer.conn.open(StreamKind::Upload).await?;
                stream.send_json(&spec).await?;
                let initial: UploadStatus = stream.recv_json().await?.context("Upload stream closed")?;
                if let Some(err) = initial.error { bail!("{err}"); }
                if initial.sealed {
                    return initial.file.context("Sealed upload missing file");
                }
                source.seek(std::io::SeekFrom::Start(initial.offset)).await?;
                let mut remaining = spec.length.saturating_sub(initial.offset);
                let mut buf = vec![0u8; CHUNK_BYTES];
                while remaining > 0 {
                    let want = (remaining as usize).min(buf.len());
                    let n = source.read(&mut buf[..want]).await?;
                    if n == 0 { bail!("Local file truncated during upload"); }
                    stream.write_all(&buf[..n]).await?;
                    remaining -= n as u64;
                }
                let after = source.metadata().await?;
                ensure!(before.len() == after.len() && before.modified()? == after.modified()?, "Attachment changed during upload");
                stream.finish()?;
                let done: UploadStatus = stream.recv_json().await?.context("Upload completion missing")?;
                if let Some(err) = done.error { bail!("{err}"); }
                done.file.context("Attachment was not published")
            }.await;
            match res {
                Ok(f) => { published = Some(f); break; }
                Err(err) if attempt == 3 || !tau_net::quic::is_connection_error(&err) => return Err(err),
                Err(_) => tokio::time::sleep(Duration::from_millis(200 << attempt)).await,
            }
        }
        let uploaded = published.context("Attachment upload failed")?;
        text.push_str(&format!("- {}: {}\n", uploaded.name, uploaded.path));
    }
    if text.chars().count() > MAX_PROMPT_CHARS {
        return Err(anyhow::anyhow!("Prompt and attachment paths are too long")).context(InvalidAttachment);
    }
    Ok(text)
}
