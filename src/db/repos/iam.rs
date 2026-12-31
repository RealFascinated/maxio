use crate::db::DbPool;
use crate::db::schema::{
    iam_access_keys, iam_managed_policies, iam_managed_policy_statements, iam_user_inline_policies,
    iam_user_policy_attachments, iam_users,
};
use crate::iam::policy::{PolicyDocument, parse_policy_document};
use crate::iam::types::{
    AccessKey, IamUser, InlinePolicy, KeyStatus, ManagedPolicy, PolicyDocumentRaw, StatementRaw,
    generate_access_key_id, generate_policy_id, generate_secret_access_key, generate_user_id,
    managed_policy_arn,
};
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use diesel_async::{AsyncConnection, RunQueryDsl};
use std::collections::HashMap;
use uuid::Uuid;

use super::{db_err, format_ts, get_conn};
use crate::storage::StorageError;

type ManagedPolicyStatementRow = (
    String,
    Option<String>,
    String,
    Vec<String>,
    Vec<String>,
    Option<serde_json::Value>,
    Option<serde_json::Value>,
);

pub struct IamRepo {
    pool: DbPool,
}

impl IamRepo {
    pub fn new(pool: DbPool) -> Self {
        Self { pool }
    }

    pub async fn lookup_by_access_key(
        &self,
        access_key_id: &str,
    ) -> Result<Option<(IamUser, AccessKey)>, StorageError> {
        let mut conn = get_conn(&self.pool).await?;

        let row: Option<(String, String, String, chrono::DateTime<Utc>)> = iam_access_keys::table
            .inner_join(iam_users::table)
            .filter(iam_access_keys::access_key_id.eq(access_key_id))
            .filter(iam_access_keys::status.eq("Active"))
            .select((
                iam_users::username,
                iam_access_keys::access_key_id,
                iam_access_keys::secret_access_key,
                iam_access_keys::created_at,
            ))
            .first(&mut conn)
            .await
            .optional()
            .map_err(db_err)?;

        let Some((username, key_id, secret, created_at)) = row else {
            return Ok(None);
        };

        let Some(user) = load_users(&mut conn, Some(&username))
            .await?
            .into_iter()
            .next()
        else {
            return Ok(None);
        };
        let key = AccessKey {
            access_key_id: key_id,
            secret_access_key: secret,
            status: KeyStatus::Active,
            created_at: format_ts(created_at),
        };
        Ok(Some((user, key)))
    }

    pub async fn lookup_by_credentials(
        &self,
        access_key_id: &str,
        secret_access_key: &str,
    ) -> Result<Option<IamUser>, StorageError> {
        let Some((user, key)) = self.lookup_by_access_key(access_key_id).await? else {
            return Ok(None);
        };
        if crate::auth::signature_v4::constant_time_eq(
            secret_access_key.as_bytes(),
            key.secret_access_key.as_bytes(),
        ) {
            Ok(Some(user))
        } else {
            Ok(None)
        }
    }

    pub async fn get_user(&self, username: &str) -> Result<Option<IamUser>, StorageError> {
        let mut conn = get_conn(&self.pool).await?;
        Ok(load_users(&mut conn, Some(username))
            .await?
            .into_iter()
            .next())
    }

    pub async fn list_users(&self) -> Result<Vec<IamUser>, StorageError> {
        let mut conn = get_conn(&self.pool).await?;
        load_users(&mut conn, None).await
    }

    /// Returns the user's inline documents followed by the attached managed documents, in
    /// `attached_policies` order. Managed policies are read in two queries however many are
    /// attached; any failure fails the whole load, so a `Deny` is never silently missing.
    pub async fn effective_policies(
        &self,
        user: &IamUser,
    ) -> Result<Vec<PolicyDocument>, StorageError> {
        let mut docs: Vec<PolicyDocument> = user
            .inline_policies
            .iter()
            .filter_map(|inline| parse_policy_document(&inline.document).ok())
            .collect();
        if user.attached_policies.is_empty() {
            return Ok(docs);
        }

        let mut conn = get_conn(&self.pool).await?;
        let names_by_arn: HashMap<String, String> = iam_managed_policies::table
            .filter(iam_managed_policies::arn.eq_any(&user.attached_policies))
            .select((iam_managed_policies::arn, iam_managed_policies::policy_name))
            .load::<(String, String)>(&mut conn)
            .await
            .map_err(db_err)?
            .into_iter()
            .collect();
        let names: Vec<String> = names_by_arn.values().cloned().collect();
        let mut statements_by_policy =
            load_managed_policy_statements(&mut conn, Some(&names)).await?;

        for name in user
            .attached_policies
            .iter()
            .filter_map(|arn| names_by_arn.get(arn))
        {
            let document = policy_document(statements_by_policy.remove(name).unwrap_or_default());
            if let Ok(doc) = parse_policy_document(&document) {
                docs.push(doc);
            }
        }
        Ok(docs)
    }

    pub async fn get_managed_policy(
        &self,
        name: &str,
    ) -> Result<Option<ManagedPolicy>, StorageError> {
        let mut conn = get_conn(&self.pool).await?;
        let row: Option<(String, String, String, chrono::DateTime<Utc>)> =
            iam_managed_policies::table
                .filter(iam_managed_policies::policy_name.eq(name))
                .select((
                    iam_managed_policies::policy_id,
                    iam_managed_policies::policy_name,
                    iam_managed_policies::arn,
                    iam_managed_policies::created_at,
                ))
                .first(&mut conn)
                .await
                .optional()
                .map_err(db_err)?;

        let Some((policy_id, policy_name, arn, created_at)) = row else {
            return Ok(None);
        };

        let document = load_managed_policy_document(&mut conn, &policy_name).await?;
        Ok(Some(ManagedPolicy {
            policy_id,
            policy_name,
            arn,
            created_at: format_ts(created_at),
            document,
        }))
    }

    pub async fn list_managed_policies(&self) -> Result<Vec<ManagedPolicy>, StorageError> {
        let mut conn = get_conn(&self.pool).await?;
        let rows: Vec<(String, String, String, chrono::DateTime<Utc>)> =
            iam_managed_policies::table
                .select((
                    iam_managed_policies::policy_id,
                    iam_managed_policies::policy_name,
                    iam_managed_policies::arn,
                    iam_managed_policies::created_at,
                ))
                .order(iam_managed_policies::policy_name.asc())
                .load(&mut conn)
                .await
                .map_err(db_err)?;

        let mut statements_by_policy = load_managed_policy_statements(&mut conn, None).await?;
        Ok(rows
            .into_iter()
            .map(|(policy_id, policy_name, arn, created_at)| {
                let statements = statements_by_policy
                    .remove(&policy_name)
                    .unwrap_or_default();
                ManagedPolicy {
                    policy_id,
                    policy_name,
                    arn,
                    created_at: format_ts(created_at),
                    document: policy_document(statements),
                }
            })
            .collect())
    }

    pub async fn create_user(&self, username: &str) -> Result<IamUser, String> {
        let mut conn = get_conn(&self.pool).await.map_err(|e| e.to_string())?;
        insert_user(&mut conn, username)
            .await
            .map_err(|e| e.to_string())?
    }

    pub async fn delete_user(&self, username: &str) -> Result<(), String> {
        let mut conn = get_conn(&self.pool).await.map_err(|e| e.to_string())?;
        let deleted = diesel::delete(iam_users::table.filter(iam_users::username.eq(username)))
            .execute(&mut conn)
            .await
            .map_err(|e| e.to_string())?;

        if deleted == 0 {
            return Err(format!("user not found: {username}"));
        }
        Ok(())
    }

    pub async fn create_access_key(&self, username: &str) -> Result<AccessKey, String> {
        let now = Utc::now();
        let key = AccessKey {
            access_key_id: generate_access_key_id(),
            secret_access_key: generate_secret_access_key(),
            status: KeyStatus::Active,
            created_at: format_ts(now),
        };

        let mut conn = get_conn(&self.pool).await.map_err(|e| e.to_string())?;
        let exists = user_exists(&mut conn, username)
            .await
            .map_err(|e| e.to_string())?;

        if !exists {
            return Err(format!("user not found: {username}"));
        }

        insert_access_key(
            &mut conn,
            username,
            &key.access_key_id,
            &key.secret_access_key,
            now,
        )
        .await
        .map_err(|e| e.to_string())?;

        Ok(key)
    }

    pub async fn delete_access_key(
        &self,
        username: &str,
        access_key_id: &str,
    ) -> Result<(), String> {
        let mut conn = get_conn(&self.pool).await.map_err(|e| e.to_string())?;
        let deleted = diesel::delete(
            iam_access_keys::table
                .filter(iam_access_keys::user_username.eq(username))
                .filter(iam_access_keys::access_key_id.eq(access_key_id)),
        )
        .execute(&mut conn)
        .await
        .map_err(|e| e.to_string())?;

        if deleted == 0 {
            return Err(format!("access key not found: {access_key_id}"));
        }
        Ok(())
    }

    pub async fn update_access_key_status(
        &self,
        username: &str,
        access_key_id: &str,
        status: KeyStatus,
    ) -> Result<(), String> {
        let status_str = match status {
            KeyStatus::Active => "Active",
            KeyStatus::Inactive => "Inactive",
        };

        let mut conn = get_conn(&self.pool).await.map_err(|e| e.to_string())?;
        let updated = diesel::update(
            iam_access_keys::table
                .filter(iam_access_keys::user_username.eq(username))
                .filter(iam_access_keys::access_key_id.eq(access_key_id)),
        )
        .set(iam_access_keys::status.eq(status_str))
        .execute(&mut conn)
        .await
        .map_err(|e| e.to_string())?;

        if updated == 0 {
            return Err(format!("access key not found: {access_key_id}"));
        }
        Ok(())
    }

    pub async fn put_user_policy(
        &self,
        username: &str,
        policy_name: &str,
        document: PolicyDocumentRaw,
    ) -> Result<(), String> {
        let mut conn = get_conn(&self.pool).await.map_err(|e| e.to_string())?;
        let exists = user_exists(&mut conn, username)
            .await
            .map_err(|e| e.to_string())?;

        if !exists {
            return Err(format!("user not found: {username}"));
        }

        parse_policy_document(&document)?;

        let json = serde_json::to_value(&document).map_err(|e| e.to_string())?;
        diesel::insert_into(iam_user_inline_policies::table)
            .values((
                iam_user_inline_policies::user_username.eq(username),
                iam_user_inline_policies::policy_name.eq(policy_name),
                iam_user_inline_policies::document.eq(json.clone()),
            ))
            .on_conflict((
                iam_user_inline_policies::user_username,
                iam_user_inline_policies::policy_name,
            ))
            .do_update()
            .set(iam_user_inline_policies::document.eq(json))
            .execute(&mut conn)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub async fn delete_user_policy(
        &self,
        username: &str,
        policy_name: &str,
    ) -> Result<(), String> {
        let mut conn = get_conn(&self.pool).await.map_err(|e| e.to_string())?;
        let deleted = diesel::delete(
            iam_user_inline_policies::table
                .filter(iam_user_inline_policies::user_username.eq(username))
                .filter(iam_user_inline_policies::policy_name.eq(policy_name)),
        )
        .execute(&mut conn)
        .await
        .map_err(|e| e.to_string())?;

        if deleted == 0 {
            return Err(format!("policy not found: {policy_name}"));
        }
        Ok(())
    }

    pub async fn attach_user_policy(&self, username: &str, policy_arn: &str) -> Result<(), String> {
        let mut conn = get_conn(&self.pool).await.map_err(|e| e.to_string())?;
        let policy_name: Option<String> = iam_managed_policies::table
            .filter(iam_managed_policies::arn.eq(policy_arn))
            .select(iam_managed_policies::policy_name)
            .first(&mut conn)
            .await
            .optional()
            .map_err(|e| e.to_string())?;

        let policy_name = policy_name.ok_or_else(|| format!("policy not found: {policy_arn}"))?;

        if !user_exists(&mut conn, username)
            .await
            .map_err(|e| e.to_string())?
        {
            return Err(format!("user not found: {username}"));
        }

        diesel::insert_into(iam_user_policy_attachments::table)
            .values((
                iam_user_policy_attachments::user_username.eq(username),
                iam_user_policy_attachments::policy_name.eq(&policy_name),
            ))
            .on_conflict((
                iam_user_policy_attachments::user_username,
                iam_user_policy_attachments::policy_name,
            ))
            .do_nothing()
            .execute(&mut conn)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub async fn detach_user_policy(&self, username: &str, policy_arn: &str) -> Result<(), String> {
        let mut conn = get_conn(&self.pool).await.map_err(|e| e.to_string())?;
        let policy_name: Option<String> = iam_managed_policies::table
            .filter(iam_managed_policies::arn.eq(policy_arn))
            .select(iam_managed_policies::policy_name)
            .first(&mut conn)
            .await
            .optional()
            .map_err(|e| e.to_string())?;

        let policy_name =
            policy_name.ok_or_else(|| format!("policy not attached: {policy_arn}"))?;

        let deleted = diesel::delete(
            iam_user_policy_attachments::table
                .filter(iam_user_policy_attachments::user_username.eq(username))
                .filter(iam_user_policy_attachments::policy_name.eq(&policy_name)),
        )
        .execute(&mut conn)
        .await
        .map_err(|e| e.to_string())?;

        if deleted == 0 {
            return Err(format!("policy not attached: {policy_arn}"));
        }
        Ok(())
    }

    pub async fn create_managed_policy(
        &self,
        name: &str,
        document: PolicyDocumentRaw,
    ) -> Result<ManagedPolicy, String> {
        let mut conn = get_conn(&self.pool).await.map_err(|e| e.to_string())?;
        // The policy row and its statement rows commit together, so a failed statement write
        // cannot leave a policy with only some of its statements.
        conn.transaction::<Result<ManagedPolicy, String>, diesel::result::Error, _>(async |conn| {
            let exists = diesel::select(diesel::dsl::exists(
                iam_managed_policies::table.filter(iam_managed_policies::policy_name.eq(name)),
            ))
            .get_result::<bool>(conn)
            .await?;

            if exists {
                return Ok(Err(format!("policy already exists: {name}")));
            }

            let now = Utc::now();
            let policy = ManagedPolicy {
                policy_id: generate_policy_id(),
                policy_name: name.to_string(),
                arn: managed_policy_arn(name),
                created_at: format_ts(now),
                document: document.clone(),
            };

            diesel::insert_into(iam_managed_policies::table)
                .values((
                    iam_managed_policies::policy_name.eq(name),
                    iam_managed_policies::policy_id.eq(&policy.policy_id),
                    iam_managed_policies::arn.eq(&policy.arn),
                    iam_managed_policies::created_at.eq(now),
                ))
                .execute(conn)
                .await?;

            store_managed_policy_statements(conn, name, &document).await?;
            Ok(Ok(policy))
        })
        .await
        .map_err(|e| e.to_string())?
    }

    pub async fn delete_managed_policy(&self, name: &str) -> Result<(), String> {
        let mut conn = get_conn(&self.pool).await.map_err(|e| e.to_string())?;
        let deleted = diesel::delete(
            iam_managed_policies::table.filter(iam_managed_policies::policy_name.eq(name)),
        )
        .execute(&mut conn)
        .await
        .map_err(|e| e.to_string())?;

        if deleted == 0 {
            return Err(format!("policy not found: {name}"));
        }
        Ok(())
    }

    pub async fn add_user_with_keys(
        &self,
        username: &str,
        access_key_id: &str,
        secret_access_key: &str,
    ) -> Result<IamUser, String> {
        let now = Utc::now();
        let key = AccessKey {
            access_key_id: access_key_id.to_string(),
            secret_access_key: secret_access_key.to_string(),
            status: KeyStatus::Active,
            created_at: format_ts(now),
        };

        let mut conn = get_conn(&self.pool).await.map_err(|e| e.to_string())?;
        // The user and its key commit together. `insert_user` returns its domain errors before
        // writing anything, so committing that outcome changes nothing.
        conn.transaction::<Result<IamUser, String>, diesel::result::Error, _>(async |conn| {
            let mut user = match insert_user(conn, username).await? {
                Ok(user) => user,
                Err(message) => return Ok(Err(message)),
            };
            insert_access_key(
                conn,
                username,
                &key.access_key_id,
                &key.secret_access_key,
                now,
            )
            .await?;
            user.access_keys.push(key);
            Ok(Ok(user))
        })
        .await
        .map_err(|e| e.to_string())?
    }
}

/// Whether an IAM user named `username` exists.
async fn user_exists(
    conn: &mut diesel_async::AsyncPgConnection,
    username: &str,
) -> diesel::QueryResult<bool> {
    diesel::select(diesel::dsl::exists(
        iam_users::table.filter(iam_users::username.eq(username)),
    ))
    .get_result::<bool>(conn)
    .await
}

/// Inserts an IAM user with no keys or policies. An invalid or taken name is returned as the inner
/// error without writing. Runs on the caller's connection so it can share a transaction.
async fn insert_user(
    conn: &mut diesel_async::AsyncPgConnection,
    username: &str,
) -> diesel::QueryResult<Result<IamUser, String>> {
    if username.is_empty() || username == crate::iam::principal::ROOT_USERNAME {
        return Ok(Err("invalid username".into()));
    }
    if user_exists(conn, username).await? {
        return Ok(Err(format!("user already exists: {username}")));
    }

    let now = Utc::now();
    let user_id = generate_user_id();
    diesel::insert_into(iam_users::table)
        .values((
            iam_users::username.eq(username),
            iam_users::user_id.eq(&user_id),
            iam_users::created_at.eq(now),
        ))
        .execute(conn)
        .await?;

    Ok(Ok(IamUser {
        user_id,
        username: username.to_string(),
        created_at: format_ts(now),
        access_keys: vec![],
        inline_policies: vec![],
        attached_policies: vec![],
    }))
}

/// Inserts an active access key owned by `username`.
async fn insert_access_key(
    conn: &mut diesel_async::AsyncPgConnection,
    username: &str,
    access_key_id: &str,
    secret_access_key: &str,
    created_at: DateTime<Utc>,
) -> diesel::QueryResult<()> {
    diesel::insert_into(iam_access_keys::table)
        .values((
            iam_access_keys::access_key_id.eq(access_key_id),
            iam_access_keys::user_username.eq(username),
            iam_access_keys::secret_access_key.eq(secret_access_key),
            iam_access_keys::status.eq("Active"),
            iam_access_keys::created_at.eq(created_at),
        ))
        .execute(conn)
        .await?;
    Ok(())
}

/// Loads IAM users with their access keys, inline policies and attached policy ARNs.
///
/// Uses a fixed number of queries regardless of user count: each child table is read once
/// and its rows are bucketed by username in memory. Pass `None` to load every user (ordered
/// by username) or `Some(username)` to load one user.
async fn load_users(
    conn: &mut diesel_async::AsyncPgConnection,
    only_username: Option<&str>,
) -> Result<Vec<IamUser>, StorageError> {
    let mut users_query = iam_users::table
        .select((
            iam_users::username,
            iam_users::user_id,
            iam_users::created_at,
        ))
        .order(iam_users::username.asc())
        .into_boxed();
    if let Some(username) = only_username {
        users_query = users_query.filter(iam_users::username.eq(username));
    }
    let user_rows: Vec<(String, String, chrono::DateTime<Utc>)> =
        users_query.load(conn).await.map_err(db_err)?;

    let mut keys_query = iam_access_keys::table
        .select((
            iam_access_keys::user_username,
            iam_access_keys::access_key_id,
            iam_access_keys::secret_access_key,
            iam_access_keys::status,
            iam_access_keys::created_at,
        ))
        .into_boxed();
    if let Some(username) = only_username {
        keys_query = keys_query.filter(iam_access_keys::user_username.eq(username));
    }
    let key_rows: Vec<(String, String, String, String, chrono::DateTime<Utc>)> =
        keys_query.load(conn).await.map_err(db_err)?;

    let mut access_keys_by_user: HashMap<String, Vec<AccessKey>> = HashMap::new();
    for (username, access_key_id, secret_access_key, status, created) in key_rows {
        access_keys_by_user
            .entry(username)
            .or_default()
            .push(AccessKey {
                access_key_id,
                secret_access_key,
                status: match status.as_str() {
                    "Active" => KeyStatus::Active,
                    _ => KeyStatus::Inactive,
                },
                created_at: format_ts(created),
            });
    }

    let mut inline_query = iam_user_inline_policies::table
        .select((
            iam_user_inline_policies::user_username,
            iam_user_inline_policies::policy_name,
            iam_user_inline_policies::document,
        ))
        .into_boxed();
    if let Some(username) = only_username {
        inline_query = inline_query.filter(iam_user_inline_policies::user_username.eq(username));
    }
    let inline_rows: Vec<(String, String, serde_json::Value)> =
        inline_query.load(conn).await.map_err(db_err)?;

    let mut inline_policies_by_user: HashMap<String, Vec<InlinePolicy>> = HashMap::new();
    for (username, policy_name, document) in inline_rows {
        if let Ok(document) = serde_json::from_value::<PolicyDocumentRaw>(document) {
            inline_policies_by_user
                .entry(username)
                .or_default()
                .push(InlinePolicy {
                    policy_name,
                    document,
                });
        }
    }

    let mut attachment_query = iam_user_policy_attachments::table
        .select((
            iam_user_policy_attachments::user_username,
            iam_user_policy_attachments::policy_name,
        ))
        .into_boxed();
    if let Some(username) = only_username {
        attachment_query =
            attachment_query.filter(iam_user_policy_attachments::user_username.eq(username));
    }
    let attachment_rows: Vec<(String, String)> =
        attachment_query.load(conn).await.map_err(db_err)?;

    let mut usernames_by_policy: HashMap<String, Vec<String>> = HashMap::new();
    for (username, policy_name) in attachment_rows {
        usernames_by_policy
            .entry(policy_name)
            .or_default()
            .push(username);
    }

    let mut arns_by_user: HashMap<String, Vec<String>> = HashMap::new();
    if !usernames_by_policy.is_empty() {
        let attached_names: Vec<String> = usernames_by_policy.keys().cloned().collect();
        let managed_rows: Vec<(String, String)> = iam_managed_policies::table
            .filter(iam_managed_policies::policy_name.eq_any(attached_names))
            .select((iam_managed_policies::policy_name, iam_managed_policies::arn))
            .load(conn)
            .await
            .map_err(db_err)?;

        for (policy_name, arn) in managed_rows {
            if let Some(usernames) = usernames_by_policy.get(&policy_name) {
                for username in usernames {
                    arns_by_user
                        .entry(username.clone())
                        .or_default()
                        .push(arn.clone());
                }
            }
        }
    }

    Ok(user_rows
        .into_iter()
        .map(|(username, user_id, created_at)| IamUser {
            access_keys: access_keys_by_user.remove(&username).unwrap_or_default(),
            inline_policies: inline_policies_by_user
                .remove(&username)
                .unwrap_or_default(),
            attached_policies: arns_by_user.remove(&username).unwrap_or_default(),
            user_id,
            username,
            created_at: format_ts(created_at),
        })
        .collect())
}

fn policy_document(statement: Vec<StatementRaw>) -> PolicyDocumentRaw {
    PolicyDocumentRaw {
        version: "2012-10-17".to_string(),
        statement,
    }
}

async fn load_managed_policy_document(
    conn: &mut diesel_async::AsyncPgConnection,
    policy_name: &str,
) -> Result<PolicyDocumentRaw, StorageError> {
    let mut statements_by_policy =
        load_managed_policy_statements(conn, Some(&[policy_name.to_string()])).await?;
    Ok(policy_document(
        statements_by_policy.remove(policy_name).unwrap_or_default(),
    ))
}

/// Loads managed policy statements (all policies, or the named ones) in a single query, bucketed
/// by policy name.
async fn load_managed_policy_statements(
    conn: &mut diesel_async::AsyncPgConnection,
    only_policy_names: Option<&[String]>,
) -> Result<HashMap<String, Vec<StatementRaw>>, StorageError> {
    let mut statements_query = iam_managed_policy_statements::table
        .select((
            iam_managed_policy_statements::policy_name,
            iam_managed_policy_statements::sid,
            iam_managed_policy_statements::effect,
            iam_managed_policy_statements::actions,
            iam_managed_policy_statements::resources,
            iam_managed_policy_statements::principal,
            iam_managed_policy_statements::condition,
        ))
        .into_boxed();
    if let Some(policy_names) = only_policy_names {
        statements_query = statements_query
            .filter(iam_managed_policy_statements::policy_name.eq_any(policy_names));
    }
    let rows: Vec<ManagedPolicyStatementRow> = statements_query.load(conn).await.map_err(db_err)?;

    let mut statements_by_policy: HashMap<String, Vec<StatementRaw>> = HashMap::new();
    for (policy_name, sid, effect, actions, resources, principal, condition) in rows {
        statements_by_policy
            .entry(policy_name)
            .or_default()
            .push(StatementRaw {
                sid,
                effect,
                action: actions,
                resource: resources,
                principal: principal.and_then(|v| serde_json::from_value(v).ok()),
                condition,
            });
    }
    Ok(statements_by_policy)
}

/// Inserts one row per statement of `document`. A principal that fails to serialize aborts the
/// write instead of being stored as no principal.
async fn store_managed_policy_statements(
    conn: &mut diesel_async::AsyncPgConnection,
    policy_name: &str,
    document: &PolicyDocumentRaw,
) -> diesel::QueryResult<()> {
    for stmt in &document.statement {
        diesel::insert_into(iam_managed_policy_statements::table)
            .values((
                iam_managed_policy_statements::id.eq(Uuid::new_v4()),
                iam_managed_policy_statements::policy_name.eq(policy_name),
                iam_managed_policy_statements::sid.eq(&stmt.sid),
                iam_managed_policy_statements::effect.eq(&stmt.effect),
                iam_managed_policy_statements::actions.eq(&stmt.action),
                iam_managed_policy_statements::resources.eq(&stmt.resource),
                iam_managed_policy_statements::principal.eq(stmt
                    .principal
                    .as_ref()
                    .map(serde_json::to_value)
                    .transpose()
                    .map_err(|e| diesel::result::Error::SerializationError(Box::new(e)))?),
                iam_managed_policy_statements::condition.eq(&stmt.condition),
            ))
            .execute(conn)
            .await?;
    }
    Ok(())
}
