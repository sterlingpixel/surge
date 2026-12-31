//! Length-prefixed postcard framing used on every control stream.

use anyhow::{Result, bail};
use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Largest accepted frame (guards against memory exhaustion by a peer).
pub const MAX_FRAME: usize = 16 << 20;

/// Serialize `msg` as `u32-LE length || postcard bytes` in a single write.
pub async fn write_msg<W, T>(w: &mut W, msg: &T) -> Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let mut buf = vec![0u8; 4];
    let buf = postcard::to_extend(msg, std::mem::take(&mut buf))?;
    let len = buf.len() - 4;
    if len > MAX_FRAME {
        bail!("frame too large: {len}");
    }
    let mut buf = buf;
    buf[..4].copy_from_slice(&(len as u32).to_le_bytes());
    w.write_all(&buf).await?;
    Ok(())
}

/// Read one frame. Returns `Ok(None)` on clean end-of-stream before a frame.
pub async fn read_msg_opt<R, T>(r: &mut R) -> Result<Option<T>>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut len = [0u8; 4];
    let mut got = 0;
    while got < 4 {
        let n = r.read(&mut len[got..]).await?;
        if n == 0 {
            if got == 0 {
                return Ok(None);
            }
            bail!("truncated frame header");
        }
        got += n;
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        bail!("frame too large: {len}");
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await?;
    Ok(Some(postcard::from_bytes(&buf)?))
}

/// Read one frame, treating end-of-stream as an error.
pub async fn read_msg<R, T>(r: &mut R) -> Result<T>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    match read_msg_opt(r).await? {
        Some(m) => Ok(m),
        None => bail!("stream closed while waiting for a message"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Hello, Msg};

    #[tokio::test]
    async fn frame_roundtrip() {
        let (mut a, mut b) = tokio::io::duplex(1024);
        let m = Msg::Hello(Hello { name: "pixel".into(), platform: "android".into(), version: 1 });
        write_msg(&mut a, &m).await.unwrap();
        drop(a);
        let got: Msg = read_msg(&mut b).await.unwrap();
        assert_eq!(got, m);
        let none: Option<Msg> = read_msg_opt(&mut b).await.unwrap();
        assert!(none.is_none());
    }

    #[tokio::test]
    async fn rejects_oversized_frame() {
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&(u32::MAX).to_le_bytes()).await.unwrap();
        let r: Result<Msg> = read_msg(&mut b).await;
        assert!(r.is_err());
    }
}
