/*  Copyright 2022-23, Juspay India Pvt Ltd
    This program is free software: you can redistribute it and/or modify it under the terms of the GNU Affero General Public License
    as published by the Free Software Foundation, either version 3 of the License, or (at your option) any later version. This program
    is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without even the implied warranty of MERCHANTABILITY
    or FITNESS FOR A PARTICULAR PURPOSE. See the GNU Affero General Public License for more details. You should have received a copy of
    the GNU Affero General Public License along with this program. If not, see <https://www.gnu.org/licenses/>.
*/

//! Decrypts the secret values of the config that are written as `kms:<base64 ciphertext>`.
//!
//! The decryption itself is `shared::tools::kms::decrypt_kms_text` (AWS KMS, key taken from the
//! ciphertext, credentials and region from the default AWS chain: `AWS_ROLE_ARN`,
//! `AWS_WEB_IDENTITY_TOKEN_FILE`, `AWS_REGION`). A value without the `kms:` prefix is used as it is,
//! so plain and encrypted values can be mixed, and no AWS client is created when nothing is encrypted.

use crate::environment::AppConfig;
use shared::tools::kms::{decrypt_kms_text, KMS_PREFIX};
use std::{fmt::Display, future::Future};

/// Replaces, in place, every value that starts with `kms:` by its decrypted text and returns the
/// names of the values it changed. The error names the value that failed, never its content.
pub async fn decrypt_values<F, Fut, E>(
    values: &mut [(&'static str, &mut String)],
    decrypt: F,
) -> Result<Vec<&'static str>, String>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<String, E>>,
    E: Display,
{
    let mut changed = Vec::new();
    for (name, value) in values.iter_mut() {
        if !value.starts_with(KMS_PREFIX) {
            continue;
        }
        **value = decrypt(value.to_string())
            .await
            .map_err(|err| format!("{}: {}", name, err))?;
        changed.push(*name);
    }
    Ok(changed)
}

/// Decrypts the secret values of the app config that are stored as `kms:...` and returns their
/// names. Nothing is contacted when none of them is encrypted.
pub async fn decrypt_app_config_secrets(
    app_config: &mut AppConfig,
) -> Result<Vec<&'static str>, String> {
    let mut values: Vec<(&'static str, &mut String)> = vec![
        ("google_api_key", &mut app_config.google_api_key),
        ("auth_api_key", &mut app_config.auth_api_key),
        ("external_gps_api_key", &mut app_config.external_gps_api_key),
        ("rider_auth_api_key", &mut app_config.rider_auth_api_key),
    ];
    decrypt_values(&mut values, |value| async move {
        decrypt_kms_text(&value)
            .await
            .map_err(|err| err.to_string())
    })
    .await
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use futures::executor::block_on;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A fake "KMS": `kms:<text>` decrypts to the text reversed, so no AWS is needed in tests.
    async fn reverse(value: String) -> Result<String, String> {
        Ok(value[KMS_PREFIX.len()..].chars().rev().collect())
    }

    async fn denied(_value: String) -> Result<String, String> {
        Err("AWS KMS Decrypt failed: AccessDeniedException".to_string())
    }

    #[test]
    fn plain_values_are_left_alone_and_nothing_is_called() {
        let calls = AtomicUsize::new(0);
        let mut key = "plain-key".to_string();
        let changed = block_on(decrypt_values(&mut [("key", &mut key)], |value| {
            calls.fetch_add(1, Ordering::SeqCst);
            async move { Ok::<String, String>(value) }
        }))
        .unwrap();
        assert!(changed.is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(key, "plain-key");
    }

    #[test]
    fn encrypted_values_are_decrypted_and_named() {
        let mut encrypted = "kms:yek-terces".to_string();
        let mut plain = "plain-key".to_string();
        let changed = block_on(decrypt_values(
            &mut [("encrypted", &mut encrypted), ("plain", &mut plain)],
            reverse,
        ))
        .unwrap();
        assert_eq!(changed, vec!["encrypted"]);
        assert_eq!(encrypted, "secret-key");
        assert_eq!(plain, "plain-key");
    }

    #[test]
    fn a_failure_names_the_field_and_hides_the_value() {
        let mut key = "kms:c2VjcmV0LWtleQ==".to_string();
        let err =
            block_on(decrypt_values(&mut [("google_api_key", &mut key)], denied)).unwrap_err();
        assert!(err.starts_with("google_api_key: "));
        assert!(err.contains("AccessDeniedException"));
        assert!(!err.contains("c2VjcmV0"));
    }

    #[test]
    fn a_failure_leaves_the_value_unchanged() {
        let mut key = "kms:abc".to_string();
        block_on(decrypt_values(&mut [("key", &mut key)], denied)).unwrap_err();
        assert_eq!(key, "kms:abc");
    }
}
