//! TLS 有序流上一次只写一个剪贴板事务. 二进制块长度为 0 表示撤销,
//! 结束标记只有在声明的所有字节都已收到时才生效. 不逐块等待回执.
use super::*;
use crate::transport::clipboard::ClipboardStamp;

const CANCEL: u32 = 0;
const COMMIT: u32 = u32::MAX;

impl ClipboardPayloadMeta {
    fn describe(payload: &ClipboardPayload) -> Self {
        let mut offset = 0;
        let mut part = |bytes: &[u8]| {
            let data = ClipboardBinaryMeta {
                offset,
                len: bytes.len() as u64,
            };
            offset += data.len;
            data
        };
        Self {
            text: payload.text.clone(),
            rich_text: payload.rich_text.clone(),
            html: payload.html.clone(),
            image: payload.image.as_ref().map(|image| part(&image.png_bytes)),
            files: payload
                .files
                .iter()
                .map(|file| ClipboardFileMeta {
                    name: file.name.clone(),
                    data: part(&file.bytes),
                })
                .collect(),
        }
    }

    pub(super) fn validate_layout(&self, total: u64) -> Result<()> {
        let mut offset = 0u64;
        for part in self
            .image
            .iter()
            .chain(self.files.iter().map(|file| &file.data))
        {
            if part.offset != offset {
                bail!("剪贴板数据范围不连续");
            }
            offset = offset.checked_add(part.len).context("剪贴板长度溢出")?;
        }
        if offset != total {
            bail!("剪贴板数据总长不匹配");
        }
        Ok(())
    }
}

impl<W: AsyncWrite + Unpin> FrameWriter<W> {
    pub(super) async fn write_clipboard(
        &mut self,
        payload: &ClipboardPayload,
        stamp: Option<ClipboardStamp>,
        cancelled: &impl Fn() -> bool,
    ) -> Result<()> {
        if cancelled() {
            return Ok(());
        }
        let len = payload.total_binary_size();
        ensure_len(
            "clipboard binary payload",
            len,
            self.limits.max_clipboard_binary_len,
        )?;
        ensure_len(
            "frame data",
            len.min(CLIPBOARD_STREAM_CHUNK_SIZE),
            self.limits.max_frame_data_len,
        )?;
        let meta = encode_payload(&ClipboardTransferHeader {
            stamp,
            payload: ClipboardPayloadMeta::describe(payload),
            binary_len: len as u64,
        })?;
        self.write_raw_frame(FRAME_CLIPBOARD_META, &meta, &[])
            .await?;
        let mut sent = 0;
        // 直接借用图片和各个文件, 不再把整批数据复制到连续中间缓冲区.
        let image = payload.image.iter().map(|image| &image.png_bytes);
        for part in image.chain(payload.files.iter().map(|file| &file.bytes)) {
            for chunk in part.chunks(CLIPBOARD_STREAM_CHUNK_SIZE) {
                if cancelled() {
                    self.inner.write_u32(CANCEL).await?;
                    tracing::debug!(?stamp, sent, len, "已取消被替换或停用的剪贴板传输");
                    return Ok(());
                }
                self.inner.write_u32(chunk.len() as u32).await?;
                self.inner.write_all(chunk).await?;
                sent += chunk.len();
            }
        }
        self.inner
            .write_u32(if cancelled() { CANCEL } else { COMMIT })
            .await?;
        Ok(())
    }
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    // 直接读到最终目标, 不为只收到了头的文件预先分配整份内存.
    async fn read_part(&mut self, part: ClipboardBinaryMeta) -> Result<Option<Vec<u8>>> {
        let len = usize::try_from(part.len)?;
        let mut bytes = Vec::new();
        while bytes.len() < len {
            let size = self.inner.read_u32().await?;
            if size == CANCEL {
                return Ok(None);
            }
            let size = size as usize;
            ensure_len(
                "clipboard chunk",
                size,
                self.limits
                    .max_frame_data_len
                    .min(CLIPBOARD_STREAM_CHUNK_SIZE),
            )?;
            let start = bytes.len();
            if size > len - start {
                bail!("剪贴板块超过声明的文件长度");
            }
            bytes.try_reserve(size)?;
            bytes.resize(start + size, 0);
            self.inner.read_exact(&mut bytes[start..]).await?;
        }
        Ok(Some(bytes))
    }

    pub(super) async fn read_clipboard_frame(
        &mut self,
        raw: RawFrame,
        reliable: bool,
    ) -> Result<Option<Frame>> {
        let header: ClipboardTransferHeader = decode_payload(&raw.meta, "无效的剪贴板头")?;
        match header.stamp {
            Some(stamp) => stamp.validate()?,
            None if reliable => bail!("缺少剪贴板交付身份"),
            None => {}
        }
        ensure_len(
            "clipboard binary payload",
            usize::try_from(header.binary_len)?,
            self.limits.max_clipboard_binary_len,
        )?;
        let meta = header.payload;
        meta.validate_layout(header.binary_len)?;
        let image = if let Some(part) = meta.image {
            let Some(png_bytes) = self.read_part(part).await? else {
                return Ok(None);
            };
            Some(ClipboardImage { png_bytes })
        } else {
            None
        };
        let mut files = Vec::with_capacity(meta.files.len());
        for file in meta.files {
            let Some(bytes) = self.read_part(file.data).await? else {
                return Ok(None);
            };
            files.push(ClipboardFile {
                name: file.name,
                bytes,
            });
        }
        match self.inner.read_u32().await? {
            CANCEL => return Ok(None),
            COMMIT => {}
            _ => bail!("剪贴板事务没有有效结束标记"),
        }
        let payload = ClipboardPayload {
            text: meta.text,
            rich_text: meta.rich_text,
            html: meta.html,
            image,
            files,
        };
        Ok(Some(match header.stamp {
            Some(stamp) => Frame::ClipboardTransfer(ClipboardTransfer {
                stamp,
                payload: std::sync::Arc::new(payload),
            }),
            None => Frame::Clipboard(payload),
        }))
    }
}
