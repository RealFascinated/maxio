use crate::common::*;
use diesel::QueryableByName;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl, SimpleAsyncConnection};
use maxio::db::repos::IamRepo;
use maxio::iam::types::{PolicyDocumentRaw, StatementRaw, managed_policy_arn};

#[tokio::test]
async fn test_iam_create_user_and_access_key() {
    let base_url = start_server().await;

    let resp = iam_action(
        &base_url,
        &[("Action", "CreateUser"), ("UserName", "alice")],
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains("<UserName>alice</UserName>"));

    let resp = iam_action(
        &base_url,
        &[("Action", "CreateAccessKey"), ("UserName", "alice")],
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    let access_key_id = extract_xml_tag(&body, "AccessKeyId").expect("access key id");
    let secret = extract_xml_tag(&body, "SecretAccessKey").expect("secret key");

    let resp = s3_request_as(
        "GET",
        &format!("{}/", base_url),
        vec![],
        &access_key_id,
        &secret,
    )
    .await;
    assert_eq!(
        resp.status(),
        403,
        "new user without policy cannot list buckets"
    );
}

#[tokio::test]
async fn test_iam_user_policy_grants_object_read() {
    let base_url = start_server().await;
    let bucket = "iam-read-bucket";

    assert_eq!(
        s3_request("PUT", &format!("{}/{bucket}", base_url), vec![])
            .await
            .status(),
        200
    );
    assert_eq!(
        s3_request(
            "PUT",
            &format!("{}/{bucket}/secret.txt", base_url),
            b"classified".to_vec(),
        )
        .await
        .status(),
        200
    );

    let (access_key_id, secret) = create_user_with_key(&base_url, "reader").await;

    let policy = r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":["s3:GetObject"],"Resource":["arn:aws:s3:::iam-read-bucket/*"]}]}"#;
    assert_eq!(
        iam_action(
            &base_url,
            &[
                ("Action", "PutUserPolicy"),
                ("UserName", "reader"),
                ("PolicyName", "read-objects"),
                ("PolicyDocument", policy),
            ],
        )
        .await
        .status(),
        200
    );

    let get = s3_request_as(
        "GET",
        &format!("{}/{bucket}/secret.txt", base_url),
        vec![],
        &access_key_id,
        &secret,
    )
    .await;
    assert_eq!(get.status(), 200);
    assert_eq!(&get.bytes().await.unwrap()[..], b"classified");

    let put = s3_request_as(
        "PUT",
        &format!("{}/{bucket}/other.txt", base_url),
        b"nope".to_vec(),
        &access_key_id,
        &secret,
    )
    .await;
    assert_eq!(put.status(), 403);
}

#[tokio::test]
async fn test_iam_list_and_delete_user() {
    let base_url = start_server().await;

    assert_eq!(
        iam_action(
            &base_url,
            &[("Action", "CreateUser"), ("UserName", "list-me")],
        )
        .await
        .status(),
        200
    );

    let list = iam_action(&base_url, &[("Action", "ListUsers")]).await;
    assert_eq!(list.status(), 200);
    let body = list.text().await.unwrap();
    assert!(body.contains("<UserName>list-me</UserName>"));

    assert_eq!(
        iam_action(
            &base_url,
            &[("Action", "DeleteUser"), ("UserName", "list-me")],
        )
        .await
        .status(),
        200
    );

    let list_after = iam_action(&base_url, &[("Action", "ListUsers")]).await;
    let body_after = list_after.text().await.unwrap();
    assert!(!body_after.contains("<UserName>list-me</UserName>"));
}

#[tokio::test]
async fn test_iam_non_admin_denied() {
    let base_url = start_server().await;

    let (access_key_id, secret) = create_user_with_key(&base_url, "bob").await;

    let body = "Action=CreateUser&UserName=carol";
    let denied = s3_request_as(
        "POST",
        &format!("{base_url}/iam"),
        body.as_bytes().to_vec(),
        &access_key_id,
        &secret,
    )
    .await;
    assert_eq!(denied.status(), 403);
}

#[tokio::test]
async fn test_list_users_matches_get_user_for_each_user() {
    let database_url = start_postgres().await;
    let pool = maxio::db::create_pool(&database_url, crate::postgres::TEST_POOL_SETTINGS)
        .await
        .unwrap();
    let repo = IamRepo::new(pool);

    let document = |effect: &str| PolicyDocumentRaw {
        version: "2012-10-17".into(),
        statement: vec![StatementRaw {
            sid: None,
            effect: effect.into(),
            action: vec!["s3:GetObject".into()],
            resource: vec!["*".into()],
            principal: None,
            condition: None,
        }],
    };

    repo.create_user("zed-no-keys").await.unwrap();
    repo.add_user_with_keys("mia-one-key", "AKIAONEKEY0000000001", "secret-one")
        .await
        .unwrap();
    repo.create_user("ada-many").await.unwrap();
    for _ in 0..3 {
        repo.create_access_key("ada-many").await.unwrap();
    }
    repo.put_user_policy("ada-many", "inline-a", document("Allow"))
        .await
        .unwrap();
    repo.put_user_policy("ada-many", "inline-b", document("Deny"))
        .await
        .unwrap();
    repo.create_managed_policy("read-only", document("Allow"))
        .await
        .unwrap();
    repo.create_managed_policy("write-only", document("Allow"))
        .await
        .unwrap();
    repo.attach_user_policy("ada-many", &managed_policy_arn("read-only"))
        .await
        .unwrap();
    repo.attach_user_policy("ada-many", &managed_policy_arn("write-only"))
        .await
        .unwrap();
    repo.attach_user_policy("mia-one-key", &managed_policy_arn("write-only"))
        .await
        .unwrap();

    let listed = repo.list_users().await.unwrap();
    let listed_names: Vec<&str> = listed.iter().map(|user| user.username.as_str()).collect();
    assert_eq!(listed_names, ["ada-many", "mia-one-key", "zed-no-keys"]);
    assert_eq!(listed[0].access_keys.len(), 3);
    assert_eq!(listed[0].inline_policies.len(), 2);
    assert_eq!(listed[0].attached_policies.len(), 2);

    for user in &listed {
        let loaded = repo.get_user(&user.username).await.unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(user).unwrap(),
            serde_json::to_value(&loaded).unwrap()
        );
    }
}

/// Makes inserts of `Deny` statement rows fail, so a policy's later statement write can fail.
async fn reject_deny_statement_rows(database_url: &str) {
    let mut connection = AsyncPgConnection::establish(database_url).await.unwrap();
    connection
        .batch_execute(
            "CREATE FUNCTION reject_deny_statement() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
               IF NEW.effect = 'Deny' THEN
                 RAISE EXCEPTION 'injected statement failure';
               END IF;
               RETURN NEW;
             END $$;
             CREATE TRIGGER reject_deny_statement BEFORE INSERT ON iam_managed_policy_statements
             FOR EACH ROW EXECUTE FUNCTION reject_deny_statement();",
        )
        .await
        .unwrap();
}

/// Removes the trigger installed by [`reject_deny_statement_rows`].
async fn allow_deny_statement_rows(database_url: &str) {
    let mut connection = AsyncPgConnection::establish(database_url).await.unwrap();
    connection
        .batch_execute(
            "DROP TRIGGER reject_deny_statement ON iam_managed_policy_statements;
             DROP FUNCTION reject_deny_statement();",
        )
        .await
        .unwrap();
}

/// Makes inserts of access keys whose id starts with `AKIAFAIL` fail.
async fn reject_failing_access_key_rows(database_url: &str) {
    let mut connection = AsyncPgConnection::establish(database_url).await.unwrap();
    connection
        .batch_execute(
            "CREATE FUNCTION reject_failing_access_key() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
               IF NEW.access_key_id LIKE 'AKIAFAIL%' THEN
                 RAISE EXCEPTION 'injected access key failure';
               END IF;
               RETURN NEW;
             END $$;
             CREATE TRIGGER reject_failing_access_key BEFORE INSERT ON iam_access_keys
             FOR EACH ROW EXECUTE FUNCTION reject_failing_access_key();",
        )
        .await
        .unwrap();
}

/// Removes the trigger installed by [`reject_failing_access_key_rows`].
async fn allow_failing_access_key_rows(database_url: &str) {
    let mut connection = AsyncPgConnection::establish(database_url).await.unwrap();
    connection
        .batch_execute(
            "DROP TRIGGER reject_failing_access_key ON iam_access_keys;
             DROP FUNCTION reject_failing_access_key();",
        )
        .await
        .unwrap();
}

#[derive(QueryableByName)]
struct RowCount {
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    rows: i64,
}

/// Counts the rows `sql` selects for `username`, through a fresh connection that sees committed state.
async fn count_rows(database_url: &str, sql: &str, username: &str) -> i64 {
    let mut connection = AsyncPgConnection::establish(database_url).await.unwrap();
    diesel::sql_query(sql)
        .bind::<diesel::sql_types::Text, _>(username)
        .get_result::<RowCount>(&mut connection)
        .await
        .unwrap()
        .rows
}

#[tokio::test]
async fn test_create_managed_policy_is_all_or_nothing() {
    let database_url = start_postgres().await;
    let pool = maxio::db::create_pool(&database_url, crate::postgres::TEST_POOL_SETTINGS)
        .await
        .unwrap();
    let repo = IamRepo::new(pool);
    let document = PolicyDocumentRaw {
        version: "2012-10-17".into(),
        statement: ["Allow", "Deny"]
            .into_iter()
            .map(|effect| StatementRaw {
                sid: None,
                effect: effect.into(),
                action: vec!["s3:GetObject".into()],
                resource: vec!["*".into()],
                principal: None,
                condition: None,
            })
            .collect(),
    };

    reject_deny_statement_rows(&database_url).await;
    let error = repo
        .create_managed_policy("split-policy", document.clone())
        .await
        .unwrap_err();
    assert!(error.contains("injected statement failure"), "{error}");
    assert_eq!(
        count_rows(
            &database_url,
            "SELECT COUNT(*) AS rows FROM iam_managed_policies WHERE policy_name = $1",
            "split-policy",
        )
        .await,
        0
    );
    assert_eq!(
        count_rows(
            &database_url,
            "SELECT COUNT(*) AS rows FROM iam_managed_policy_statements WHERE policy_name = $1",
            "split-policy",
        )
        .await,
        0
    );

    allow_deny_statement_rows(&database_url).await;
    repo.create_managed_policy("split-policy", document)
        .await
        .unwrap();
    assert_eq!(
        count_rows(
            &database_url,
            "SELECT COUNT(*) AS rows FROM iam_managed_policy_statements WHERE policy_name = $1",
            "split-policy",
        )
        .await,
        2
    );
}

#[tokio::test]
async fn test_add_user_with_keys_is_all_or_nothing() {
    let database_url = start_postgres().await;
    let pool = maxio::db::create_pool(&database_url, crate::postgres::TEST_POOL_SETTINGS)
        .await
        .unwrap();
    let repo = IamRepo::new(pool);

    reject_failing_access_key_rows(&database_url).await;
    let error = repo
        .add_user_with_keys("doomed-user", "AKIAFAIL00000000001", "secret-doomed")
        .await
        .unwrap_err();
    assert!(error.contains("injected access key failure"), "{error}");
    assert_eq!(
        count_rows(
            &database_url,
            "SELECT COUNT(*) AS rows FROM iam_users WHERE username = $1",
            "doomed-user",
        )
        .await,
        0
    );

    allow_failing_access_key_rows(&database_url).await;
    let user = repo
        .add_user_with_keys("doomed-user", "AKIAFAIL00000000001", "secret-doomed")
        .await
        .unwrap();
    assert_eq!(user.username, "doomed-user");
    assert_eq!(user.access_keys.len(), 1);
    assert_eq!(
        count_rows(
            &database_url,
            "SELECT COUNT(*) AS rows FROM iam_access_keys WHERE user_username = $1",
            "doomed-user",
        )
        .await,
        1
    );
}

/// Renames an IAM table in the test's own database so every query against it fails, the way a
/// database outage would, without stopping the server.
async fn rename_iam_table(database_url: &str, from: &str, to: &str) {
    let mut connection = AsyncPgConnection::establish(database_url).await.unwrap();
    connection
        .batch_execute(&format!("ALTER TABLE {from} RENAME TO {to}"))
        .await
        .unwrap();
}

/// Returns the status of a console login with the given IAM user credentials.
async fn console_login_status(base_url: &str, access_key: &str, secret_key: &str) -> u16 {
    client()
        .post(format!("{base_url}/api/auth/login"))
        .json(&serde_json::json!({"accessKey": access_key, "secretKey": secret_key}))
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
async fn test_iam_reads_report_database_errors_instead_of_empty_results() {
    let (handle, _storage, _meta, database_url) = start_server_with_database().await;
    let base_url = handle.to_string();
    // The root session needs no database lookup, so it keeps working during the outage.
    let session = console_login(&base_url).await;
    let created = create_console_user(&base_url, &session, "outage-user").await;
    let (access_key, secret_key) = console_access_key(&created);
    let document = r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":["s3:GetObject"],"Resource":["*"]}]}"#;
    let created_policy = iam_action(
        &base_url,
        &[
            ("Action", "CreatePolicy"),
            ("PolicyName", "outage-policy"),
            ("PolicyDocument", document),
        ],
    )
    .await;
    assert_eq!(created_policy.status(), 200);
    assert_eq!(
        console_login_status(&base_url, &access_key, "wrong-secret").await,
        401
    );

    let login = client()
        .post(format!("{base_url}/api/auth/login"))
        .json(&serde_json::json!({"accessKey": access_key, "secretKey": secret_key}))
        .send()
        .await
        .unwrap();
    let user_cookie = login.headers()["set-cookie"].to_str().unwrap();
    let user_cookie = user_cookie.split(';').next().unwrap().to_string();
    // Drops the user's key from the IAM cache, so its session needs the database.
    let evicted = iam_action(
        &base_url,
        &[
            ("Action", "UpdateAccessKey"),
            ("UserName", "outage-user"),
            ("AccessKeyId", &access_key),
            ("Status", "Active"),
        ],
    )
    .await;
    assert_eq!(evicted.status(), 200);

    rename_iam_table(&database_url, "iam_users", "iam_users_offline").await;
    rename_iam_table(
        &database_url,
        "iam_managed_policies",
        "iam_managed_policies_offline",
    )
    .await;

    for path in ["auth/check", "buckets"] {
        let signed_in = client()
            .get(format!("{base_url}/api/{path}"))
            .header("cookie", &user_cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(signed_in.status(), 500, "{path}");
    }
    // One more than the login limiter allows: database errors must not count as failed attempts,
    // or the restored login below would be rate limited.
    for _ in 0..11 {
        assert_eq!(
            console_login_status(&base_url, &access_key, &secret_key).await,
            500
        );
    }
    let list_users = client()
        .get(format!("{base_url}/api/users"))
        .header("cookie", format!("maxio_session={session}"))
        .send()
        .await
        .unwrap();
    assert_eq!(list_users.status(), 500);
    let list_policies = client()
        .get(format!("{base_url}/api/policies"))
        .header("cookie", format!("maxio_session={session}"))
        .send()
        .await
        .unwrap();
    assert_eq!(list_policies.status(), 500);
    let get_policy = client()
        .get(format!("{base_url}/api/policies/outage-policy"))
        .header("cookie", format!("maxio_session={session}"))
        .send()
        .await
        .unwrap();
    assert_eq!(get_policy.status(), 500);
    assert_eq!(
        iam_action(&base_url, &[("Action", "ListUsers")])
            .await
            .status(),
        500
    );
    assert_eq!(
        iam_action(
            &base_url,
            &[("Action", "GetPolicy"), ("PolicyName", "outage-policy")],
        )
        .await
        .status(),
        500
    );
    assert_eq!(
        iam_action(&base_url, &[("Action", "ListPolicies")])
            .await
            .status(),
        500
    );

    rename_iam_table(&database_url, "iam_users_offline", "iam_users").await;
    rename_iam_table(
        &database_url,
        "iam_managed_policies_offline",
        "iam_managed_policies",
    )
    .await;

    assert_eq!(
        console_login_status(&base_url, &access_key, &secret_key).await,
        200
    );
    let users = client()
        .get(format!("{base_url}/api/users"))
        .header("cookie", format!("maxio_session={session}"))
        .send()
        .await
        .unwrap();
    assert_eq!(users.status(), 200);
    let users: serde_json::Value = users.json().await.unwrap();
    assert!(field_strings(&users["users"], "username").contains(&"outage-user".to_string()));
    let policy = iam_action(
        &base_url,
        &[("Action", "GetPolicy"), ("PolicyName", "outage-policy")],
    )
    .await;
    assert_eq!(policy.status(), 200);
    assert!(policy.text().await.unwrap().contains("outage-policy"));
    assert_eq!(
        iam_action(&base_url, &[("Action", "ListUsers")])
            .await
            .status(),
        200
    );
}
