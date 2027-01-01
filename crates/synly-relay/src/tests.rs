use super::*;
use crate::RelayConfig;
use tokio::net::TcpListener;

const TOKEN: &str = "test-bearer-token-1";

async fn start() -> RelayConfig {
    let config = toml::from_str(&format!("bearer_token = \"{TOKEN}\"")).unwrap();
    let app = router(config).unwrap();
    let prefix = "/path1/path2/synly";
    let app = axum::Router::new().nest(prefix, app);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server_url = format!("http://{}{prefix}/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    RelayConfig { server_url, bearer_token: TOKEN.into() }
}

fn host(id: u128) -> RelayHost {
    RelayHost { device_id: Uuid::from_u128(id), device_name: "同名电脑".into(), protocol_version: 24 }
}

#[tokio::test]
async fn authenticated_discovery_and_directed_join() {
    let config = start().await;
    let mut wrong = config.clone();
    wrong.bearer_token = "test-bearer-token-2".into();
    assert!(wrong.browse().await.is_err());
    assert!(wrong.register(&host(1)).await.is_err());
    let mut plain = config.clone();
    plain.server_url = "http://example.org".into();
    assert!(plain.validate().is_err());
    assert!(!format!("{config:?}").contains(TOKEN));
    assert!(config.browse().await.unwrap().is_empty());

    timeout(Duration::from_secs(5), async {
        let (a, b) = (host(1), host(2));
        let join = async {
            while config.browse().await.unwrap().len() < 2 { tokio::task::yield_now().await; }
            assert!(config.register(&a).await.is_err());
            assert!(wrong.join(b.device_id).await.is_err());
            assert!(config.join(host(3).device_id).await.is_err());
            assert_eq!(config.browse().await.unwrap(), [a.clone(), b.clone()]);
            let second = config.join(b.device_id).await.unwrap();
            assert_eq!(config.browse().await.unwrap(), std::slice::from_ref(&a));
            let first = config.join(a.device_id).await.unwrap();
            (first, second)
        };
        let (first, second, (mut join_a, mut join_b)) = tokio::join!(config.register(&a), config.register(&b), join);
        let (mut first, mut second) = (first.unwrap(), second.unwrap());
        assert!(config.browse().await.unwrap().is_empty());
        second.stream.write_u8(42).await.unwrap();
        assert_eq!(join_b.stream.read_u8().await.unwrap(), 42);
        let bytes: Vec<u8> = (0..=255).cycle().take(2 * 1024 * 1024).collect();
        let mut received = vec![0; bytes.len()];
        tokio::try_join!(first.stream.write_all(&bytes), join_a.stream.read_exact(&mut received)).unwrap();
        assert_eq!(received, bytes);
        join_a.stream.write_u8(7).await.unwrap();
        assert_eq!(first.stream.read_u8().await.unwrap(), 7);
        drop(join_a);
        assert!(first.stream.read_u8().await.is_err());
    }).await.unwrap();
}
