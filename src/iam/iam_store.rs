use std::sync::Arc;

use async_trait::async_trait;

use crate::storage::StorageError;

use super::policy::PolicyDocument;
use super::types::*;

#[async_trait]
pub trait IamStore: Send + Sync {
    /// `Ok(None)` means the key is unknown or inactive; `Err` means that could not be decided.
    async fn lookup_by_access_key(
        &self,
        access_key_id: &str,
    ) -> Result<Option<(IamUser, AccessKey)>, StorageError>;
    /// `Ok(None)` means the credentials do not match; `Err` means the store could not check them.
    async fn lookup_by_credentials(
        &self,
        access_key_id: &str,
        secret_access_key: &str,
    ) -> Result<Option<IamUser>, StorageError>;
    async fn get_user(&self, username: &str) -> Result<Option<IamUser>, StorageError>;
    async fn list_users(&self) -> Result<Vec<IamUser>, StorageError>;
    /// The user's identity policies. Callers must refuse access on `Err`: a policy that could
    /// not be loaded may hold a `Deny`.
    async fn effective_policies(
        &self,
        user: &IamUser,
    ) -> Result<Arc<Vec<PolicyDocument>>, StorageError>;
    /// `Ok(None)` means no policy has that name; `Err` means the store could not tell.
    async fn get_managed_policy(&self, name: &str) -> Result<Option<ManagedPolicy>, StorageError>;
    async fn list_managed_policies(&self) -> Result<Vec<ManagedPolicy>, StorageError>;
    async fn create_user(&self, username: &str) -> Result<IamUser, String>;
    async fn delete_user(&self, username: &str) -> Result<(), String>;
    async fn create_access_key(&self, username: &str) -> Result<AccessKey, String>;
    async fn delete_access_key(&self, username: &str, access_key_id: &str) -> Result<(), String>;
    async fn update_access_key_status(
        &self,
        username: &str,
        access_key_id: &str,
        status: KeyStatus,
    ) -> Result<(), String>;
    async fn put_user_policy(
        &self,
        username: &str,
        policy_name: &str,
        document: PolicyDocumentRaw,
    ) -> Result<(), String>;
    async fn delete_user_policy(&self, username: &str, policy_name: &str) -> Result<(), String>;
    async fn attach_user_policy(&self, username: &str, policy_arn: &str) -> Result<(), String>;
    async fn detach_user_policy(&self, username: &str, policy_arn: &str) -> Result<(), String>;
    async fn create_managed_policy(
        &self,
        name: &str,
        document: PolicyDocumentRaw,
    ) -> Result<ManagedPolicy, String>;
    async fn delete_managed_policy(&self, name: &str) -> Result<(), String>;
    async fn add_user_with_keys(
        &self,
        username: &str,
        access_key_id: &str,
        secret_access_key: &str,
    ) -> Result<IamUser, String>;
}
