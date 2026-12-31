use clap::Subcommand;

use crate::cli::{load_iam_store, print_iam_cache_notice};
use crate::iam::policy::parse_writable_policy;
use crate::iam::types::{generate_access_key_id, generate_secret_access_key};

#[derive(Subcommand, Debug)]
pub enum UserCmd {
    Add {
        #[arg(long)]
        username: String,
        /// Set together with `--secret-key`; omit both to generate a key pair.
        #[arg(long, requires = "secret_key")]
        access_key: Option<String>,
        /// Set together with `--access-key`; omit both to generate a key pair.
        #[arg(long, requires = "access_key")]
        secret_key: Option<String>,
        #[arg(long, env = "MAXIO_DATABASE_URL")]
        database_url: String,
    },
    List {
        #[arg(long, env = "MAXIO_DATABASE_URL")]
        database_url: String,
    },
    Delete {
        #[arg(long)]
        username: String,
        #[arg(long, env = "MAXIO_DATABASE_URL")]
        database_url: String,
    },
    CreateKey {
        #[arg(long)]
        username: String,
        #[arg(long, env = "MAXIO_DATABASE_URL")]
        database_url: String,
    },
    DeleteKey {
        #[arg(long)]
        username: String,
        #[arg(long)]
        access_key_id: String,
        #[arg(long, env = "MAXIO_DATABASE_URL")]
        database_url: String,
    },
    PutPolicy {
        #[arg(long)]
        username: String,
        #[arg(long)]
        policy_name: String,
        #[arg(long)]
        document: String,
        #[arg(long, env = "MAXIO_DATABASE_URL")]
        database_url: String,
    },
    AttachPolicy {
        #[arg(long)]
        username: String,
        #[arg(long)]
        policy_arn: String,
        #[arg(long, env = "MAXIO_DATABASE_URL")]
        database_url: String,
    },
}

pub async fn run(cmd: UserCmd) -> anyhow::Result<()> {
    match cmd {
        UserCmd::Add {
            username,
            access_key,
            secret_key,
            database_url,
        } => {
            let store = load_iam_store(&database_url).await?;
            match (access_key, secret_key) {
                (Some(access_key), Some(secret_key)) => {
                    store
                        .add_user_with_keys(&username, &access_key, &secret_key)
                        .await
                        .map_err(|error| anyhow::anyhow!(error))?;
                    println!("✓ user {username} created");
                }
                _ => {
                    let access_key_id = generate_access_key_id();
                    let secret_access_key = generate_secret_access_key();
                    store
                        .add_user_with_keys(&username, &access_key_id, &secret_access_key)
                        .await
                        .map_err(|error| anyhow::anyhow!(error))?;
                    println!("✓ user {username} created");
                    println!("access_key_id={access_key_id}");
                    println!("secret_access_key={secret_access_key}");
                }
            }
        }
        UserCmd::List { database_url } => {
            let store = load_iam_store(&database_url).await?;
            for u in store.list_users().await? {
                println!(
                    "{} ({}) keys={}",
                    u.username,
                    u.user_id,
                    u.access_keys.len()
                );
            }
        }
        UserCmd::Delete {
            username,
            database_url,
        } => {
            let store = load_iam_store(&database_url).await?;
            store
                .delete_user(&username)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
            println!("✓ user {username} deleted");
            print_iam_cache_notice();
        }
        UserCmd::CreateKey {
            username,
            database_url,
        } => {
            let store = load_iam_store(&database_url).await?;
            let key = store
                .create_access_key(&username)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
            println!("access_key_id={}", key.access_key_id);
            println!("secret_access_key={}", key.secret_access_key);
        }
        UserCmd::DeleteKey {
            username,
            access_key_id,
            database_url,
        } => {
            let store = load_iam_store(&database_url).await?;
            store
                .delete_access_key(&username, &access_key_id)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
            println!("✓ access key deleted");
            print_iam_cache_notice();
        }
        UserCmd::PutPolicy {
            username,
            policy_name,
            document,
            database_url,
        } => {
            let store = load_iam_store(&database_url).await?;
            let doc = parse_writable_policy(&document).map_err(|e| anyhow::anyhow!(e))?;
            store
                .put_user_policy(&username, &policy_name, doc)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
            println!("✓ inline policy attached");
            print_iam_cache_notice();
        }
        UserCmd::AttachPolicy {
            username,
            policy_arn,
            database_url,
        } => {
            let store = load_iam_store(&database_url).await?;
            store
                .attach_user_policy(&username, &policy_arn)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
            println!("✓ managed policy attached");
            print_iam_cache_notice();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser, Debug)]
    struct UserTestCli {
        #[command(subcommand)]
        command: UserCmd,
    }

    #[test]
    fn test_user_add_rejects_access_key_without_secret_key() {
        let error = UserTestCli::try_parse_from([
            "maxio",
            "add",
            "--username",
            "alice",
            "--access-key",
            "AKIAONLYACCESSKEY01",
            "--database-url",
            "postgres://localhost/maxio",
        ])
        .unwrap_err();
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn test_user_add_rejects_secret_key_without_access_key() {
        let error = UserTestCli::try_parse_from([
            "maxio",
            "add",
            "--username",
            "alice",
            "--secret-key",
            "onlysecretkey",
            "--database-url",
            "postgres://localhost/maxio",
        ])
        .unwrap_err();
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
    }
}
