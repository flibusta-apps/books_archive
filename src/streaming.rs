use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, ReadBuf},
    sync::{mpsc, oneshot, OwnedSemaphorePermit},
};

pub struct BodyReader {
    rx: mpsc::Receiver<Vec<u8>>,
    terminal_error: oneshot::Receiver<std::io::Error>,
    pending: std::io::Cursor<Vec<u8>>,
}
impl AsyncRead for BodyReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.pending.position() as usize == self.pending.get_ref().len() {
            match self.rx.poll_recv(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => {
                    // The producer publishes any error before closing the data channel.
                    return Poll::Ready(self.terminal_error.try_recv().map_or(Ok(()), Err));
                }
                Poll::Ready(Some(chunk)) => self.pending = std::io::Cursor::new(chunk),
            }
        }
        let start = self.pending.position() as usize;
        let n = buf.remaining().min(self.pending.get_ref().len() - start);
        buf.put_slice(&self.pending.get_ref()[start..start + n]);
        self.pending.set_position((start + n) as u64);
        Poll::Ready(Ok(()))
    }
}
pub fn idle_stream(
    mut reader: Pin<Box<dyn AsyncRead + Send>>,
    permit: Arc<OwnedSemaphorePermit>,
    idle: Duration,
) -> tokio_util::io::ReaderStream<BodyReader> {
    let (tx, rx) = mpsc::channel(1);
    let (error_tx, terminal_error) = oneshot::channel();
    tokio::spawn(async move {
        let _permit = permit;
        loop {
            let progress = async {
                let mut buf = vec![0; 64 * 1024];
                let mut read_buf = ReadBuf::new(&mut buf);
                std::future::poll_fn(|cx| reader.as_mut().poll_read(cx, &mut read_buf)).await?;
                let n = read_buf.filled().len();
                if n == 0 {
                    return Ok(false);
                }
                buf.truncate(n);
                Ok::<_, std::io::Error>(tx.send(buf).await.is_ok())
            };
            let error = tokio::select! {
                _ = tx.closed() => break,
                result = tokio::time::timeout(idle, progress) => match result {
                    Ok(Ok(true)) => continue,
                    Ok(Ok(false)) => break,
                    Ok(Err(e)) => e,
                    Err(_) => std::io::Error::new(std::io::ErrorKind::TimedOut, "response body idle timeout"),
                }
            };
            // Backpressure must not hide the error or keep the download slot busy.
            let _ = error_tx.send(error);
            break;
        }
    });
    tokio_util::io::ReaderStream::new(BodyReader {
        rx,
        terminal_error,
        pending: std::io::Cursor::new(Vec::new()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    #[tokio::test]
    async fn unpolled_body_releases_slot_on_timeout_and_drop() {
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let permit = Arc::new(slots.clone().acquire_owned().await.unwrap());
        let stream = idle_stream(
            Box::pin(std::io::Cursor::new(vec![1; 256 * 1024])),
            permit,
            Duration::from_millis(20),
        );
        let permit = tokio::time::timeout(Duration::from_secs(1), slots.clone().acquire_owned())
            .await
            .unwrap()
            .unwrap();
        let error = axum::body::Body::from_stream(stream)
            .collect()
            .await
            .expect_err("the body must report timeout even with a full channel");
        assert_eq!(error.to_string(), "response body idle timeout");
        drop(permit);
        let permit = Arc::new(slots.clone().acquire_owned().await.unwrap());
        let stream = idle_stream(
            Box::pin(std::io::Cursor::new(vec![1; 256 * 1024])),
            permit,
            Duration::from_secs(60),
        );
        drop(stream);
        let _permit = tokio::time::timeout(Duration::from_secs(1), slots.acquire())
            .await
            .unwrap()
            .unwrap();
    }
}
