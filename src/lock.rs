use anyhow::{Context, Result};
use std::fs::{File, OpenOptions};
use std::path::Path;

pub fn hold(state_dir: &Path, name: &str) -> Result<File> {
    let dir = state_dir.join("locks");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(format!("{name}.lock"));
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)?;
    file.lock()
        .with_context(|| format!("locking {}", path.display()))?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn a_second_holder_waits_for_the_first() {
        let dir = std::env::temp_dir().join(format!("heimdall-lock-{}", std::process::id()));
        let first = hold(&dir, "shop-staging").unwrap();
        let (tx, rx) = mpsc::channel();
        let d2 = dir.clone();
        thread::spawn(move || {
            let _second = hold(&d2, "shop-staging").unwrap();
            tx.send(()).unwrap();
        });
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        drop(first);
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn different_names_do_not_block_each_other() {
        let dir = std::env::temp_dir().join(format!("heimdall-lock2-{}", std::process::id()));
        let _a = hold(&dir, "a").unwrap();
        let _b = hold(&dir, "b").unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }
}
