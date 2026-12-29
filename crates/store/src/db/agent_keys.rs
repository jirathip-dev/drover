use anyhow::{Context, Result};
use std::fs::File;
use std::io::Read;
use std::path::Path;

const SYSTEM_RANDOM: &str = "/dev/urandom";

pub(super) fn generate_token() -> Result<String> {
    token_from(Path::new(SYSTEM_RANDOM))
}

fn token_from(random: &Path) -> Result<String> {
    let mut secret = [0u8; 32];
    File::open(random)
        .and_then(|mut source| source.read_exact(&mut secret))
        .with_context(|| {
            format!(
                "no agent key was made: cannot read random bytes from {}",
                random.display()
            )
        })?;
    let hex: String = secret.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("drv_{hex}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bug_143_no_key_is_made_without_random_bytes_from_the_system() -> Result<()> {
        for broken in ["/dev/null", "/nonexistent/random"] {
            let said = token_from(Path::new(broken)).err().map(|e| format!("{e:#}"));
            assert!(said.is_some_and(|e| e.contains("no agent key was made")), "{broken}");
        }
        let (one, two) = (generate_token()?, generate_token()?);
        assert_ne!(one, two);
        for token in [one, two] {
            let hex = token.strip_prefix("drv_").unwrap_or_default();
            assert!(hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()), "{token}");
        }
        Ok(())
    }
}
