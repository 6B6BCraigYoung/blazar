use super::*;
use std::process::Stdio;
use tokio::process::Command;

fn fixture(script: &str, output: &Path) -> tokio::process::Child {
    Command::new("/bin/sh")
        .args(["-c", script, "pulse-test"])
        .arg(output)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

#[tokio::test]
async fn slow_model_writes_leave_the_ssh_pulse_channel_live() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("pulses");
    let mut pulse = fixture(r#"printf 'ready\n'; exec /bin/cat > "$1""#, &file);
    let input = pulse_ready(&mut pulse).await.unwrap();
    let (mut writer, mut reader) = tokio::io::duplex(16);
    let frame = vec![b'a'; 128 * 1024];
    let send = async {
        writer.write_all(&frame).await?;
        writer.shutdown().await?;
        Ok(())
    };
    let receive = async {
        let mut prefix = [0; 16];
        reader.read_exact(&mut prefix).await?;
        // Keep the model input full until a pulse has arrived after the
        // immediate one. This would deadlock if both used a single writer.
        while std::fs::read(&file).unwrap_or_default().len() < 2 {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).await?;
        assert_eq!(prefix, [b'a'; 16]);
        assert_eq!(rest, frame[16..]);
        Ok(())
    };
    tokio::time::timeout(Duration::from_secs(8), async {
        tokio::try_join!(with_heartbeat(&mut pulse, input, send), receive)
    })
    .await
    .unwrap()
    .unwrap();
    reap_exec(&mut pulse).await;
    assert!(pulse.try_wait().unwrap().unwrap().success());
    assert!(std::fs::read(file).unwrap().iter().all(|b| *b == b'.'));
}

#[tokio::test]
async fn invalid_ready_or_an_exited_pulse_cannot_keep_the_model_running() {
    let dir = tempfile::tempdir().unwrap();
    let mut bad = fixture("printf 'nope!\\n'", dir.path());
    assert!(pulse_ready(&mut bad).await.is_err());
    reap_exec(&mut bad).await;

    let mut lost = fixture(
        "printf 'ready\\n'; /bin/dd bs=1 count=1 of=/dev/null",
        dir.path(),
    );
    let input = pulse_ready(&mut lost).await.unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        with_heartbeat(&mut lost, input, std::future::pending()),
    )
    .await
    .unwrap();
    assert!(result.is_err());
    reap_exec(&mut lost).await;
}
