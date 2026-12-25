//! File uploads and downloads.

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use remota_core::Result;
use remota_core::http::{FileBody, HostResponse};
use remota_core::traits::{TransferHost, UploadRequest};
use serde_json::json;

use crate::connection::{BodyError, Request};
use crate::target::encode_path;

const WRITE_SIZE: usize = 65536;

pub fn upload(request: &mut Request<'_>, host: &dyn TransferHost) -> HostResponse {
    store_upload(request, host).unwrap_or_else(HostResponse::from)
}

fn store_upload(request: &mut Request<'_>, host: &dyn TransferHost) -> Result<HostResponse> {
    let owned = |name: &str| request.header(name).map(str::to_owned);
    let destination = request
        .header("x-destination")
        .unwrap_or("downloads")
        .to_lowercase();
    let is_directory = request
        .header("x-entry-type")
        .is_some_and(|kind| kind.eq_ignore_ascii_case("directory"));
    let mut target = host.create_upload(UploadRequest {
        filename: owned("x-filename").unwrap_or_else(|| "file".into()),
        destination: destination.clone(),
        relative_path: owned("x-relative-path"),
        transfer_id: owned("x-transfer-id"),
        is_directory,
        destination_path: owned("x-destination-path"),
    })?;
    let size = match target.file.take().filter(|_| !is_directory) {
        Some(file) => receive_file(request, file, &target.path)?,
        None => {
            while request.next_chunk()?.is_some() {}
            0
        }
    };
    let name = target
        .path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    Ok(HostResponse::json(&json!({
        "name": name,
        "path": target.relative_path,
        "destination": destination,
        "size": size,
    })))
}

/// Writes the body to `file`, and deletes it again if the body does not arrive whole.
fn receive_file(request: &mut Request<'_>, mut file: File, path: &Path) -> Result<u64, BodyError> {
    let received = copy_body(request, &mut file);
    drop(file);
    if received.is_err() {
        let _ = fs::remove_file(path);
    }
    received
}

fn copy_body(request: &mut Request<'_>, file: &mut File) -> Result<u64, BodyError> {
    let mut size = 0;
    let mut pending = Vec::new();
    while let Some(chunk) = request.next_chunk()? {
        request.pace(chunk.len())?;
        size += chunk.len() as u64;
        if pending.is_empty() {
            pending = chunk;
        } else {
            pending.extend(chunk);
        }
        if pending.len() >= WRITE_SIZE {
            file.write_all(&pending)?;
            pending.clear();
        }
    }
    file.write_all(&pending)?;
    Ok(size)
}

pub fn download(request: &Request<'_>, host: &dyn TransferHost) -> HostResponse {
    let entry = request
        .query
        .get("token")
        .filter(|token| !token.is_empty())
        .and_then(|token| host.lookup_download(token))
        .and_then(|(path, name)| Some((FileBody::open(&path).ok()?, name)));
    let Some((file, name)) = entry else {
        return HostResponse::error("File is no longer available.", 404);
    };
    let headers = [
        ("content-type", "application/octet-stream".to_owned()),
        ("cache-control", "no-store".to_owned()),
        ("x-frame-options", "DENY".to_owned()),
        ("content-disposition", content_disposition(&name)),
    ];
    HostResponse {
        status: 200,
        headers: headers.map(|(name, value)| (name.to_owned(), value)).into(),
        body: Vec::new(),
        file: Some(file),
    }
}

/// Gives the exact name to current browsers and an ASCII version of it to old ones.
fn content_disposition(name: &str) -> String {
    let ascii: String = name
        .chars()
        .map(|c| if c.is_ascii() && c != '"' { c } else { '_' })
        .collect();
    format!(
        "attachment; filename=\"{ascii}\"; filename*=UTF-8''{}",
        encode_path(name)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disposition_quotes_and_encodes_the_name() {
        assert_eq!(
            content_disposition("文件 \"café\".png"),
            "attachment; filename=\"__ _caf__.png\"; filename*=UTF-8''%E6%96%87%E4%BB%B6%20%22caf%C3%A9%22.png"
        );
    }
}
