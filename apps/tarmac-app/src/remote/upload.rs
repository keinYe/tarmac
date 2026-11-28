//! Remote image validation, chunked upload protocol (`upload`), and paste formatting
//! (`docs/app-remote-spec.md` & `apps/desktop/src/image-upload.ts`).

use std::future::Future;

use tarmac_proto::{
    Request, UNKNOWN_REQUEST_TYPE, UPLOAD_MAX_BYTES, UPLOAD_PART_BYTES, UploadKind,
};

fn starts_with_at(bytes: &[u8], offset: usize, prefix: &[u8]) -> bool {
    bytes
        .get(offset..offset + prefix.len())
        .is_some_and(|slice| slice == prefix)
}

/// Detects supported image format strictly by file header signature, never filename extension.
pub fn image_kind(bytes: &[u8]) -> Option<UploadKind> {
    if starts_with_at(bytes, 0, &[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]) {
        Some(UploadKind::Png)
    } else if starts_with_at(bytes, 0, &[0xff, 0xd8, 0xff]) {
        Some(UploadKind::Jpg)
    } else if starts_with_at(bytes, 0, b"GIF87a") || starts_with_at(bytes, 0, b"GIF89a") {
        Some(UploadKind::Gif)
    } else if starts_with_at(bytes, 0, b"RIFF") && starts_with_at(bytes, 8, b"WEBP") {
        Some(UploadKind::Webp)
    } else {
        None
    }
}

pub fn new_upload_id() -> String {
    let mut bytes = [0u8; 16];
    let _ = getrandom::fill(&mut bytes);
    let mut hex = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

pub fn validate_image(bytes: &[u8]) -> Result<UploadKind, String> {
    let Some(kind) = image_kind(bytes) else {
        return Err("只支持 PNG、JPEG、GIF、WebP 图片".to_owned());
    };
    if bytes.is_empty() {
        return Err("图片内容为空".to_owned());
    }
    if bytes.len() > UPLOAD_MAX_BYTES {
        return Err(format!("图片超过 {} MB", UPLOAD_MAX_BYTES / 1024 / 1024));
    }
    Ok(kind)
}

/// Normalizes clipboard or dropped image bytes to PNG/JPEG/GIF/WebP (converting Windows `CF_DIB` BMP to PNG).
pub fn normalize_clipboard_image(bytes: &[u8]) -> Result<Vec<u8>, String> {
    if image_kind(bytes).is_some() {
        validate_image(bytes)?;
        return Ok(bytes.to_vec());
    }
    if starts_with_at(bytes, 0, b"BM") {
        let decoded = image::load_from_memory_with_format(bytes, image::ImageFormat::Bmp)
            .map_err(|e| format!("解析 BMP 剪贴板图片失败：{e}"))?;
        let mut png = Vec::new();
        decoded
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .map_err(|e| format!("转换 PNG 失败：{e}"))?;
        validate_image(&png)?;
        return Ok(png);
    }
    Err("只支持 PNG、JPEG、GIF、WebP 图片".to_owned())
}

/// Uploads `bytes` in sequential `UPLOAD_PART_BYTES` parts and returns the saved remote path.
pub async fn upload_image_with<F, Fut>(
    bytes: &[u8],
    session_id: &str,
    instance_id: &str,
    mut send: F,
) -> Result<String, String>
where
    F: FnMut(Request) -> Fut,
    Fut: Future<Output = Result<serde_json::Value, String>>,
{
    let kind = validate_image(bytes)?;
    let upload_id = new_upload_id();
    let total_parts = bytes.len().div_ceil(UPLOAD_PART_BYTES) as u32;
    let mut last_value = serde_json::Value::Null;

    for (index, chunk) in bytes.chunks(UPLOAD_PART_BYTES).enumerate() {
        let req = Request::Upload {
            session_id: session_id.to_owned(),
            instance_id: instance_id.to_owned(),
            upload_id: upload_id.clone(),
            kind,
            part: index as u32,
            parts: total_parts,
            data: chunk.to_vec(),
        };
        last_value = send(req).await.map_err(|err| {
            if err.contains(UNKNOWN_REQUEST_TYPE) {
                "远程主机 Tarmac 版本过旧，不支持贴图上传，请升级到同一版本".to_owned()
            } else {
                err
            }
        })?;
    }

    last_value
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "会话所在主机没有返回图片路径".to_owned())
}

pub fn format_uploaded_paths(paths: &[String]) -> String {
    paths.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tarmac_proto::valid_upload_id;

    const PNG_SIG: [u8; 8] = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];

    #[test]
    fn image_kinds_come_from_file_signature_not_name() {
        let mut png = PNG_SIG.to_vec();
        png.push(0);
        assert_eq!(image_kind(&png), Some(UploadKind::Png));
        assert_eq!(image_kind(&[0xff, 0xd8, 0xff, 0xe0]), Some(UploadKind::Jpg));
        assert_eq!(image_kind(b"GIF87a..."), Some(UploadKind::Gif));
        assert_eq!(image_kind(b"GIF89a..."), Some(UploadKind::Gif));
        assert_eq!(
            image_kind(&[
                b'R', b'I', b'F', b'F', 0, 0, 0, 0, b'W', b'E', b'B', b'P', b'V', b'P', b'8', b' '
            ]),
            Some(UploadKind::Webp)
        );
        assert_eq!(image_kind(b"RIFF\0\0\0\0WAVE"), None);
        assert_eq!(image_kind(b"hello"), None);
        assert_eq!(image_kind(&PNG_SIG[..4]), None);
    }

    #[tokio::test]
    async fn uploads_image_in_ordered_parts_and_returns_path() {
        let mut image = vec![0u8; UPLOAD_PART_BYTES * 2 + 123];
        image[..PNG_SIG.len()].copy_from_slice(&PNG_SIG);
        for (idx, b) in image.iter_mut().enumerate().skip(PNG_SIG.len()) {
            *b = (idx % 251) as u8;
        }

        let sent = Arc::new(Mutex::new(Vec::new()));
        let sent_ref = Arc::clone(&sent);
        let saved = upload_image_with(&image, "s", "i", move |req| {
            let sent_inner = Arc::clone(&sent_ref);
            async move {
                let Request::Upload {
                    part,
                    parts,
                    kind,
                    session_id,
                    instance_id,
                    upload_id,
                    data,
                } = req
                else {
                    panic!("expected Upload request");
                };
                assert!(valid_upload_id(&upload_id));
                let is_last = part + 1 == parts;
                sent_inner.lock().unwrap().push((
                    part,
                    parts,
                    kind,
                    session_id,
                    instance_id,
                    upload_id,
                    data,
                ));
                if is_last {
                    Ok(serde_json::Value::String("/data/uploads/s/x.png".into()))
                } else {
                    Ok(serde_json::Value::Null)
                }
            }
        })
        .await
        .unwrap();

        assert_eq!(saved, "/data/uploads/s/x.png");
        let records = sent.lock().unwrap();
        assert_eq!(records.len(), 3);
        let upload_ids: std::collections::HashSet<&str> =
            records.iter().map(|r| r.5.as_str()).collect();
        assert_eq!(upload_ids.len(), 1);
        for (i, rec) in records.iter().enumerate() {
            assert_eq!(rec.0, i as u32);
            assert_eq!(rec.1, 3);
            assert_eq!(rec.2, UploadKind::Png);
            assert_eq!(rec.3, "s");
            assert_eq!(rec.4, "i");
        }
        let reassembled: Vec<u8> = records.iter().flat_map(|r| r.6.clone()).collect();
        assert_eq!(reassembled, image);
    }

    #[tokio::test]
    async fn non_images_oversized_and_missing_path_or_old_daemon_are_rejected() {
        let calls = Arc::new(Mutex::new(0usize));
        let calls_ref = Arc::clone(&calls);
        let err = upload_image_with(b"not an image", "s", "i", move |_| {
            *calls_ref.lock().unwrap() += 1;
            async { Ok(serde_json::Value::Null) }
        })
        .await
        .unwrap_err();
        assert!(err.contains("PNG"));
        assert_eq!(*calls.lock().unwrap(), 0);

        let mut huge = vec![0u8; UPLOAD_MAX_BYTES + 1];
        huge[..PNG_SIG.len()].copy_from_slice(&PNG_SIG);
        let calls_ref = Arc::clone(&calls);
        let err = upload_image_with(&huge, "s", "i", move |_| {
            *calls_ref.lock().unwrap() += 1;
            async { Ok(serde_json::Value::Null) }
        })
        .await
        .unwrap_err();
        assert!(err.contains("超过"));
        assert_eq!(*calls.lock().unwrap(), 0);

        let mut small = PNG_SIG.to_vec();
        small.extend_from_slice(&[1, 2, 3]);
        let err = upload_image_with(&small, "s", "i", |_| async { Ok(serde_json::Value::Null) })
            .await
            .unwrap_err();
        assert!(err.contains("没有返回图片路径"));

        let err = upload_image_with(&small, "s", "i", |_| async {
            Err(UNKNOWN_REQUEST_TYPE.to_owned())
        })
        .await
        .unwrap_err();
        assert!(err.contains("版本过旧"));
    }

    #[test]
    fn normalize_clipboard_image_converts_bmp_to_png_and_rejects_invalid() {
        let mut bmp = Vec::new();
        let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([255, 0, 0, 255]));
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut bmp), image::ImageFormat::Bmp)
            .unwrap();
        assert!(bmp.starts_with(b"BM"));

        let converted = normalize_clipboard_image(&bmp).unwrap();
        assert_eq!(image_kind(&converted), Some(UploadKind::Png));
        assert!(validate_image(&converted).is_ok());

        let err = normalize_clipboard_image(b"not an image").unwrap_err();
        assert!(err.contains("PNG"));
    }
}
