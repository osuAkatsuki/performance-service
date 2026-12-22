//! One Redis connection for many concurrent players: a connection each would use up the host's ports.

use std::sync::{Mutex, MutexGuard, PoisonError};

use redis::aio::MultiplexedConnection;
use redis::{Client, RedisResult};

pub struct SharedRedis {
    client: Client,
    connection: Mutex<Option<MultiplexedConnection>>,
}

impl SharedRedis {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            connection: Mutex::new(None),
        }
    }

    /// The shared connection, opened if there is none. Players that find none at the same moment
    /// each open one, and the last is kept.
    pub async fn connection(&self) -> RedisResult<MultiplexedConnection> {
        let shared = self.lock().clone();
        if let Some(connection) = shared {
            return Ok(connection);
        }

        let connection = self.client.get_multiplexed_async_connection().await?;
        *self.lock() = Some(connection.clone());
        Ok(connection)
    }

    /// Makes the next player open a new connection. Call it after any error: a connection whose
    /// server vanished only times out, and would fail every player after it.
    pub fn discard_connection(&self) {
        *self.lock() = None;
    }

    fn lock(&self) -> MutexGuard<'_, Option<MultiplexedConnection>> {
        self.connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    /// A server that answers OK to every command, and how many connections it accepted.
    async fn fake_redis() -> (Client, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = Client::open(format!("redis://{}", listener.local_addr().unwrap())).unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let count = accepted.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut request = [0; 4096];
                    while let Ok(1..) = socket.read(&mut request).await {
                        let commands = request.iter().filter(|byte| **byte == b'*').count();
                        request = [0; 4096];
                        let _ = socket
                            .write_all("+OK\r\n".repeat(commands).as_bytes())
                            .await;
                    }
                });
            }
        });
        (client, accepted)
    }

    #[tokio::test]
    async fn players_share_a_connection_until_an_error() {
        let (client, accepted) = fake_redis().await;
        let redis = SharedRedis::new(client);
        assert_eq!(accepted.load(Ordering::SeqCst), 0);

        redis.connection().await.unwrap();
        redis.connection().await.unwrap();
        assert_eq!(accepted.load(Ordering::SeqCst), 1);

        redis.discard_connection();
        redis.connection().await.unwrap();
        assert_eq!(accepted.load(Ordering::SeqCst), 2);
    }
}
