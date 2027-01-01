use super::*;
use crate::{RelayConfig, Role};
use tokio::net::TcpListener;

const TOKEN: &str = "test-bearer-token-1";

async fn start() -> RelayConfig {
    let app = router(Config {
        version: 1,
        groups: HashMap::from([
            ("home".into(), TOKEN.into()),
            ("office".into(), "test-bearer-token-2".into()),
        ]),
    })
    .unwrap();
    // 模拟反向代理剥离多级前缀, 不在根路径提供服务.
    let prefix = "/path1/path2/synly";
    let app = axum::Router::new().nest(prefix, app);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server_url = format!("http://{}{prefix}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    RelayConfig {
        server_url,
        group: "home".into(),
        bearer_token: TOKEN.into(),
    }
}

#[tokio::test]
async fn authentication_and_group_isolation() {
    let config = start().await;
    let mut wrong = config.clone();
    wrong.bearer_token = "test-bearer-token-2".into();
    assert!(wrong.connect(Role::Host).await.is_err());
    let mut plain = config.clone();
    plain.server_url = "http://example.org".into();
    assert!(plain.validate().is_err());
    assert!(!format!("{config:?}").contains(TOKEN));

    timeout(Duration::from_secs(5), async {
        let mut host_config = config.clone();
        host_config.server_url.push('/');
        let host = host_config.connect(Role::Host);
        tokio::pin!(host);
        let join = async {
            loop {
                let other = RelayConfig {
                    group: "office".into(),
                    ..wrong.clone()
                };
                assert!(other.connect(Role::Join).await.is_err());
                if let Ok(tunnel) = config.connect(Role::Join).await {
                    break tunnel;
                }
                tokio::task::yield_now().await;
            }
        };
        let (host, mut join) = tokio::join!(host.as_mut(), join);
        let mut host = host.unwrap();
        let bytes: Vec<u8> = (0..=255).cycle().take(2 * 1024 * 1024).collect();
        let mut received = vec![0; bytes.len()];
        tokio::try_join!(
            host.stream.write_all(&bytes),
            join.stream.read_exact(&mut received)
        )
        .unwrap();
        assert_eq!(received, bytes);
        join.stream.write_u8(42).await.unwrap();
        assert_eq!(host.stream.read_u8().await.unwrap(), 42);
        drop(join);
        assert!(host.stream.read_u8().await.is_err());
    })
    .await
    .unwrap();
}
