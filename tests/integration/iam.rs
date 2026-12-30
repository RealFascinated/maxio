use crate::common::*;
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

    assert_eq!(
        iam_action(
            &base_url,
            &[("Action", "CreateUser"), ("UserName", "reader")],
        )
        .await
        .status(),
        200
    );

    let key_resp = iam_action(
        &base_url,
        &[("Action", "CreateAccessKey"), ("UserName", "reader")],
    )
    .await;
    let key_body = key_resp.text().await.unwrap();
    let access_key_id = extract_xml_tag(&key_body, "AccessKeyId").unwrap();
    let secret = extract_xml_tag(&key_body, "SecretAccessKey").unwrap();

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

    assert_eq!(
        iam_action(&base_url, &[("Action", "CreateUser"), ("UserName", "bob")],)
            .await
            .status(),
        200
    );

    let key_resp = iam_action(
        &base_url,
        &[("Action", "CreateAccessKey"), ("UserName", "bob")],
    )
    .await;
    let key_body = key_resp.text().await.unwrap();
    let access_key_id = extract_xml_tag(&key_body, "AccessKeyId").unwrap();
    let secret = extract_xml_tag(&key_body, "SecretAccessKey").unwrap();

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
    let (_postgres, database_url) = start_postgres().await;
    maxio::db::run_migrations(&database_url).await.unwrap();
    let pool = maxio::db::create_pool(&database_url, Default::default())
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
            serde_json::to_value(&loaded).unwrap(),
            "list_users record differs from get_user for {}",
            user.username
        );
    }
}
