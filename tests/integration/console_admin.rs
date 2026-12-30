use crate::common::*;

#[tokio::test]
async fn test_console_admin_create_and_list_users() {
    let base_url = start_server().await;
    let session = console_login(&base_url).await;

    create_console_user(&base_url, &session, "console-user").await;

    let list = client()
        .get(format!("{}/api/users", base_url))
        .header("cookie", format!("maxio_session={session}"))
        .send()
        .await
        .unwrap();
    assert_eq!(list.status(), 200);
    let body: serde_json::Value = list.json().await.unwrap();
    let names = field_strings(&body["users"], "username");
    assert!(names.iter().any(|n| n == "console-user"));
}

#[tokio::test]
async fn test_deleted_iam_user_session_rejected() {
    let base_url = start_server().await;
    let admin_session = console_login(&base_url).await;

    let create_body = create_console_user(&base_url, &admin_session, "ephemeral-user").await;
    let (access_key, secret_key) = console_access_key(&create_body);

    let user_session = console_login_with_creds(&base_url, &access_key, &secret_key).await;

    let delete = client()
        .delete(format!("{}/api/users/ephemeral-user", base_url))
        .header("cookie", format!("maxio_session={admin_session}"))
        .header("origin", &*base_url)
        .send()
        .await
        .unwrap();
    assert_eq!(delete.status(), 200);

    let check = client()
        .get(format!("{}/api/auth/check", base_url))
        .header("cookie", format!("maxio_session={user_session}"))
        .send()
        .await
        .unwrap();
    assert_eq!(check.status(), 401);

    let buckets = client()
        .get(format!("{}/api/buckets", base_url))
        .header("cookie", format!("maxio_session={user_session}"))
        .send()
        .await
        .unwrap();
    assert_eq!(buckets.status(), 401);
}

#[tokio::test]
async fn test_console_auth_check_and_logout() {
    let base_url = start_server().await;

    let check_before = client()
        .get(format!("{}/api/auth/check", base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(check_before.status(), 401);

    let session = console_login(&base_url).await;

    let check = client()
        .get(format!("{}/api/auth/check", base_url))
        .header("cookie", format!("maxio_session={session}"))
        .send()
        .await
        .unwrap();
    assert_eq!(check.status(), 200);

    let logout = client()
        .post(format!("{}/api/auth/logout", base_url))
        .header("cookie", format!("maxio_session={session}"))
        .header("origin", &*base_url)
        .send()
        .await
        .unwrap();
    assert_eq!(logout.status(), 200);

    let buckets = client()
        .get(format!("{}/api/buckets", base_url))
        .header("cookie", format!("maxio_session={session}"))
        .send()
        .await
        .unwrap();
    assert_eq!(buckets.status(), 401);

    let check_after = client()
        .get(format!("{}/api/auth/check", base_url))
        .header("cookie", format!("maxio_session={session}"))
        .send()
        .await
        .unwrap();
    assert_eq!(check_after.status(), 401);
}

#[tokio::test]
async fn test_console_metrics_api() {
    let base_url = start_server().await;
    let session = console_login(&base_url).await;

    assert_eq!(
        s3_request("PUT", &format!("{}/metrics-bucket", base_url), vec![])
            .await
            .status(),
        200
    );

    let resp = client()
        .get(format!("{}/api/metrics", base_url))
        .header("cookie", format!("maxio_session={session}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(body.get("storageTotals").is_some());
}
