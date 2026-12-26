//! Consumer group setup.

use redis::{AsyncCommands, Client};

/// Creates the group (and the stream if missing). Safe to call repeatedly.
pub async fn create_group(
    client: &Client,
    stream_name: &str,
    group_name: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut con = client.get_multiplexed_async_connection().await?;

    let result: Result<(), _> = con
        .xgroup_create_mkstream(stream_name, group_name, "0")
        .await;

    match result {
        Ok(()) => tracing::info!(
            group = group_name,
            stream = stream_name,
            "consumer group created"
        ),
        Err(err) if err.code() == Some("BUSYGROUP") => {
            tracing::debug!(group = group_name, "consumer group already exists")
        }
        Err(err) => return Err(err.into()),
    }

    Ok(())
}
