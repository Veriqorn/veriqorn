//! bcrypt passwords, readable and writable by the Bun backend.

use crate::server::error::HttpError;
use tokio::sync::Semaphore;

pub const COST: u32 = 12;

/// Compared when the account does not exist, so the response takes as long as
/// it does for a wrong password. Nobody knows its password.
const UNKNOWN_ACCOUNT_HASH: &str = "$2b$12$9y3hDjrO6syhHc9ErDtQheLz652YFiUWcdPL5VJYnpFXQq3lNpm1q";

/// Runs bcrypt off the async threads, at most one job per CPU.
pub struct PasswordHasher(Semaphore);

impl Default for PasswordHasher {
    fn default() -> Self {
        let cpus = std::thread::available_parallelism().map_or(1, usize::from);
        Self(Semaphore::new(cpus))
    }
}

impl PasswordHasher {
    pub async fn hash(&self, password: &str) -> Result<String, HttpError> {
        let password = password.to_owned();
        self.run(move || bcrypt::hash(password, COST)).await
    }

    /// `None` as the hash stands for an unknown account and never matches.
    pub async fn verify(&self, password: &str, hash: Option<&str>) -> Result<bool, HttpError> {
        let known = hash.is_some();
        let hash = hash.unwrap_or(UNKNOWN_ACCOUNT_HASH).to_owned();
        let password = password.to_owned();
        // An unreadable stored hash is a password that never matches.
        let matches = self
            .run(move || Ok(bcrypt::verify(password, &hash).unwrap_or(false)))
            .await?;
        Ok(known && matches)
    }

    async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T, bcrypt::BcryptError> + Send + 'static,
    ) -> Result<T, HttpError> {
        let _permit = self.0.acquire().await.map_err(HttpError::internal)?;
        tokio::task::spawn_blocking(work)
            .await
            .map_err(HttpError::internal)?
            .map_err(HttpError::internal)
    }
}

/// Whether the hash was made with a lower cost than new hashes.
pub fn is_outdated(hash: &str) -> bool {
    hash.split('$')
        .nth(2)
        .and_then(|cost| cost.parse::<u32>().ok())
        .is_some_and(|cost| cost < COST)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Made by the bcrypt npm package that the Bun backend uses.
    const LONG_PASSWORD: &str =
        "Synthetic-Long-1-0123456789012345678901234567890123456789012345678901234567890-tail";
    const FROM_BUN: [(&str, &str); 3] = [
        (
            "Synthetic-Пароль-1",
            "$2b$12$4lYJmN0Bj/VqmjtdhOm9POXjJ82wxvorJaG8GOqMlBbG7aTf8st0a",
        ),
        (
            LONG_PASSWORD,
            "$2b$12$zmStp8h.M5zWi.QoXGKoDebIKm10wH3MspxYD.UqxWOnogN82gIcy",
        ),
        (
            "Synthetic-Old-1",
            "$2b$10$PDikmWO15SiRVOafjKQOyuOccJagYI2SNofa5WRZvp9QzkFZ92Xym",
        ),
    ];

    #[tokio::test]
    async fn hashes_from_bun_verify() {
        let hasher = PasswordHasher::default();
        for (password, hash) in FROM_BUN {
            assert!(hasher.verify(password, Some(hash)).await.unwrap(), "{hash}");
            assert!(
                !hasher
                    .verify("Synthetic-Other-1", Some(hash))
                    .await
                    .unwrap()
            );
        }
        assert_eq!(
            FROM_BUN.map(|(_, hash)| is_outdated(hash)),
            [false, false, true]
        );
    }

    #[tokio::test]
    async fn new_hashes_have_the_format_bun_expects() {
        let hasher = PasswordHasher::default();
        let hash = hasher.hash("Synthetic-Pass-1").await.unwrap();
        assert!(hash.starts_with("$2b$12$") && hash.len() == 60);
        assert!(
            hasher
                .verify("Synthetic-Pass-1", Some(&hash))
                .await
                .unwrap()
        );
        assert!(!hasher.verify("Synthetic-Pass-1", None).await.unwrap());
        assert!(
            !hasher
                .verify("Synthetic-Pass-1", Some("not a hash"))
                .await
                .unwrap()
        );
    }
}
