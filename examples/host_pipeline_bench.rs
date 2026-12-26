use redis::Client;
use std::time::Instant;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = Client::open("redis://127.0.0.1:6379")?;
    let mut con = client.get_multiplexed_async_connection().await?;

    let stream = "host-pipeline-benchmark";
    let total = 100_000usize;
    let batch_size = 2000usize;

    let start = Instant::now();
    let mut completed = 0usize;

    for batch_start in (0..total).step_by(batch_size) {
        let batch_end = (batch_start + batch_size).min(total);

        let mut pipe = redis::pipe();

        for i in batch_start..batch_end {
            let value = i.to_string();

            pipe.cmd("XADD")
                .arg(stream)
                .arg("*")
                .arg("message")
                .arg(value);
        }

        let ids: Vec<String> = pipe.query_async(&mut con).await?;
        completed += ids.len();
    }

    let elapsed = start.elapsed();
    let seconds = elapsed.as_secs_f64();

    println!("Messages: {completed}");
    println!("Batch size: {batch_size}");
    println!("Elapsed: {:.2} seconds", seconds);
    println!("Throughput: {:.2} XADD/sec", completed as f64 / seconds);

    let _: usize = redis::cmd("DEL").arg(stream).query_async(&mut con).await?;

    Ok(())
}
