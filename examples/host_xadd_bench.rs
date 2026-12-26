use redis::{AsyncCommands, Client};
use std::time::Instant;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = Client::open("redis://127.0.0.1:6379")?;
    let mut con = client.get_multiplexed_async_connection().await?;

    let stream = "host-xadd-benchmark";
    let total = 100_000usize;

    let start = Instant::now();

    for i in 0..total {
        let value = i.to_string();

        let _: String = con
            .xadd(stream, "*", &[("message", value.as_str())])
            .await?;
    }

    let elapsed = start.elapsed();
    let seconds = elapsed.as_secs_f64();

    println!("Messages: {total}");
    println!("Elapsed: {:.2} seconds", seconds);
    println!("Throughput: {:.2} XADD/sec", total as f64 / seconds);

    let _: () = con.del(stream).await?;

    Ok(())
}
