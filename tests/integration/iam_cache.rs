//! Revocation and failure behaviour of the IAM cache, driven through the S3 API.
//!
//! Loads are paused or broken from a second database session: `LOCK TABLE` holds a load
//! mid-flight, renaming a table makes it fail.

use crate::common::*;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl, SimpleAsyncConnection};
use maxio::auth::signing_key_cache::SigningKeyCache;
use maxio::iam::{CachingIamStore, IamStore, PgIamStore};
use maxio::server;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use testcontainers::ContainerAsync;
use testcontainers_modules::postgres::Postgres;

const ARN_PREFIX: &str = "arn:aws:iam::maxio:policy/";
const BUCKET: &str = "iam-cache";

struct Server {
    url: String,
    database_url: String,
    access_key_id: String,
    secret: String,
    _data_dir: TempDir,
    _postgres: ContainerAsync<Postgres>,
}

impl Server {
    /// A server with the production caching IAM store, one object and the user `alice`.
    async fn start() -> Self {
        let data_dir = TempDir::new().unwrap();
        let path = data_dir.path().to_str().unwrap().to_string();
        let (postgres, database_url) = start_postgres().await;
        let storage = create_storage(&path, &database_url).await;
        let config = Arc::new(test_config(path, database_url.clone(), ""));
        let mut state = test_app_state(storage, config).await;
        state.user_store = Arc::new(CachingIamStore::new(
            Arc::new(PgIamStore::new(state.db_pool.clone())),
            Duration::from_secs(300),
            Arc::new(SigningKeyCache::new(None, 100)),
            None,
            100,
        )) as Arc<dyn IamStore>;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = server::build_router(state);
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });

        for (target, body) in [
            (format!("{url}/{BUCKET}"), vec![]),
            (format!("{url}/{BUCKET}/object"), b"data".to_vec()),
        ] {
            assert_eq!(s3_request("PUT", &target, body).await.status(), 200);
        }
        iam(&url, &[("Action", "CreateUser"), ("UserName", "alice")]).await;
        let body = iam(
            &url,
            &[("Action", "CreateAccessKey"), ("UserName", "alice")],
        )
        .await;
        Self {
            access_key_id: extract_xml_tag(&body, "AccessKeyId").unwrap(),
            secret: extract_xml_tag(&body, "SecretAccessKey").unwrap(),
            url,
            database_url,
            _data_dir: data_dir,
            _postgres: postgres,
        }
    }

    /// Creates a managed policy on `s3:GetObject` and attaches it to `alice`.
    async fn attach(&self, name: &str, effect: &str) {
        let document = format!(
            r#"{{"Version":"2012-10-17","Statement":[{{"Effect":"{effect}","Action":["s3:GetObject"],"Resource":["arn:aws:s3:::{BUCKET}/*"]}}]}}"#
        );
        iam(
            &self.url,
            &[
                ("Action", "CreatePolicy"),
                ("PolicyName", name),
                ("PolicyDocument", &document),
            ],
        )
        .await;
        iam(
            &self.url,
            &[
                ("Action", "AttachUserPolicy"),
                ("UserName", "alice"),
                ("PolicyArn", &format!("{ARN_PREFIX}{name}")),
            ],
        )
        .await;
    }

    async fn detach(&self, name: &str) {
        iam(
            &self.url,
            &[
                ("Action", "DetachUserPolicy"),
                ("UserName", "alice"),
                ("PolicyArn", &format!("{ARN_PREFIX}{name}")),
            ],
        )
        .await;
    }

    /// Bucket policy that lets anyone read, so only an identity `Deny` blocks `alice`.
    async fn allow_everyone(&self) {
        let policy = format!(
            r#"{{"Version":"2012-10-17","Statement":[{{"Effect":"Allow","Principal":"*","Action":["s3:GetObject"],"Resource":["arn:aws:s3:::{BUCKET}/*"]}}]}}"#
        );
        let response = s3_request(
            "PUT",
            &format!("{}/{BUCKET}?policy", self.url),
            policy.into_bytes(),
        )
        .await;
        assert!(response.status().is_success(), "{}", response.status());
    }

    async fn get(&self) -> u16 {
        s3_request_as(
            "GET",
            &format!("{}/{BUCKET}/object", self.url),
            vec![],
            &self.access_key_id,
            &self.secret,
        )
        .await
        .status()
        .as_u16()
    }

    async fn database(&self) -> AsyncPgConnection {
        AsyncPgConnection::establish(&self.database_url)
            .await
            .unwrap()
    }

    /// Starts a `GET` that stalls while reading `table`, runs `revoke`, then lets it finish.
    async fn get_while_revoking(&self, table: &str, revoke: impl Future<Output = ()>) {
        let mut locker = self.database().await;
        locker
            .batch_execute(&format!(
                "BEGIN; LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE"
            ))
            .await
            .unwrap();
        let stalled = async {
            self.get().await;
        };
        let revoke_then_release = async {
            let mut observer = self.database().await;
            while diesel::sql_query(
                "UPDATE pg_database SET datname = datname WHERE datname = current_database() \
                 AND EXISTS (SELECT 1 FROM pg_stat_activity WHERE wait_event_type = 'Lock')",
            )
            .execute(&mut observer)
            .await
            .unwrap()
                == 0
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            revoke.await;
            locker.batch_execute("COMMIT").await.unwrap();
        };
        tokio::join!(stalled, revoke_then_release);
    }

    async fn rename(&self, from: &str, to: &str) {
        self.database()
            .await
            .batch_execute(&format!("ALTER TABLE {from} RENAME TO {to}"))
            .await
            .unwrap();
    }
}

async fn iam(url: &str, parameters: &[(&str, &str)]) -> String {
    let response = iam_action(url, parameters).await;
    assert_eq!(response.status(), 200, "{parameters:?}");
    response.text().await.unwrap()
}

#[tokio::test]
async fn detach_takes_effect_at_once_on_a_warm_cache() {
    let server = Server::start().await;
    server.attach("read", "Allow").await;
    assert_eq!(server.get().await, 200);
    server.detach("read").await;
    assert_eq!(server.get().await, 403);
    server.attach("read-again", "Allow").await;
    assert_eq!(server.get().await, 200);
}

#[tokio::test]
async fn detach_during_a_policy_load_is_not_undone_by_it() {
    let server = Server::start().await;
    server.attach("read", "Allow").await;
    server
        .get_while_revoking("iam_managed_policy_statements", server.detach("read"))
        .await;
    assert_eq!(server.get().await, 403);
}

#[tokio::test]
async fn deactivation_during_a_key_load_is_not_undone_by_it() {
    let server = Server::start().await;
    server.attach("read", "Allow").await;
    server
        .get_while_revoking("iam_user_inline_policies", async {
            iam(
                &server.url,
                &[
                    ("Action", "UpdateAccessKey"),
                    ("UserName", "alice"),
                    ("AccessKeyId", &server.access_key_id),
                    ("Status", "Inactive"),
                ],
            )
            .await;
        })
        .await;
    assert_eq!(server.get().await, 403);
}

#[tokio::test]
async fn deleted_user_stops_working_at_once() {
    let server = Server::start().await;
    server.attach("read", "Allow").await;
    assert_eq!(server.get().await, 200);
    iam(
        &server.url,
        &[("Action", "DeleteUser"), ("UserName", "alice")],
    )
    .await;
    assert_eq!(server.get().await, 403);
}

#[tokio::test]
async fn deleted_policy_stops_granting_at_once() {
    let server = Server::start().await;
    server.attach("read", "Allow").await;
    assert_eq!(server.get().await, 200);
    iam(
        &server.url,
        &[("Action", "DeletePolicy"), ("PolicyName", "read")],
    )
    .await;
    assert_eq!(server.get().await, 403);
}

#[tokio::test]
async fn failed_policy_load_neither_grants_nor_is_cached() {
    let server = Server::start().await;
    server.allow_everyone().await;
    server.attach("deny", "Deny").await;
    server
        .rename("iam_managed_policy_statements", "hidden")
        .await;
    assert_eq!(server.get().await, 500, "the Deny could not be loaded");
    server
        .rename("hidden", "iam_managed_policy_statements")
        .await;
    assert_eq!(server.get().await, 403, "the Deny applies once loadable");
}

#[tokio::test]
async fn failed_user_load_does_not_grant() {
    let server = Server::start().await;
    server.allow_everyone().await;
    assert_eq!(server.get().await, 200);
    // Attaching evicts the cached user while the access key stays cached.
    server.attach("deny", "Deny").await;
    server.rename("iam_user_inline_policies", "hidden").await;
    assert_eq!(server.get().await, 500);
    server.rename("hidden", "iam_user_inline_policies").await;
    assert_eq!(server.get().await, 403);
}

#[tokio::test]
async fn failed_key_load_is_not_an_unknown_key() {
    let server = Server::start().await;
    server.attach("read", "Allow").await;
    server.rename("iam_user_inline_policies", "hidden").await;
    assert_eq!(server.get().await, 500);
    server.rename("hidden", "iam_user_inline_policies").await;
    assert_eq!(server.get().await, 200);
}
