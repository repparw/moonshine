use aes::cipher::{Array, BlockModeEncrypt, InnerIvInit, KeyInit as AesKeyInit, KeyIvInit};
use aes_gcm::{
	Aes128Gcm, Key, Nonce, Tag,
	aead::{Aead, AeadInPlace, KeyInit as GcmKeyInit},
};
use inout::block_padding::Pkcs7;

/// Reusable AES-128-GCM cipher that caches the expanded key schedule across packets
/// and encrypts/decrypts into caller-provided buffers without per-packet allocations.
pub(crate) struct CachedAes128Gcm {
	cached_key_id: i64,
	cached_key: [u8; 16],
	cipher: Option<Aes128Gcm>,
}

impl CachedAes128Gcm {
	pub(crate) fn new() -> Self {
		Self {
			cached_key_id: i64::MIN,
			cached_key: [0u8; 16],
			cipher: None,
		}
	}

	/// Return the cached `Aes128Gcm` cipher, regenerating the key schedule only
	/// when `key_id` or `key` changes.
	fn cipher_for(&mut self, key_id: i64, key: &[u8]) -> Result<&Aes128Gcm, aes_gcm::Error> {
		let key_arr: &[u8; 16] = match key.try_into() {
			Ok(arr) => arr,
			Err(_) => {
				self.cipher = None;
				return Err(aes_gcm::Error);
			},
		};

		if self.cipher.is_none() || self.cached_key_id != key_id || &self.cached_key != key_arr {
			let gcm_key = Key::<Aes128Gcm>::from_slice(key_arr);
			self.cipher = Some(Aes128Gcm::new(gcm_key));
			self.cached_key_id = key_id;
			self.cached_key = *key_arr;
		}

		Ok(self.cipher.as_ref().expect("cipher initialized above"))
	}

	/// Encrypt `plaintext` into `out` (overwriting its contents while preserving capacity)
	/// and write the 16-byte authentication tag into `tag`.
	#[allow(dead_code)]
	pub(crate) fn encrypt_into(
		&mut self,
		key_id: i64,
		key: &[u8],
		iv: &[u8; 12],
		plaintext: &[u8],
		out: &mut Vec<u8>,
		tag: &mut [u8; 16],
	) -> Result<(), aes_gcm::Error> {
		let cipher = self.cipher_for(key_id, key)?;
		out.clear();
		out.extend_from_slice(plaintext);
		let computed_tag = cipher.encrypt_in_place_detached(Nonce::from_slice(iv), b"", out)?;
		tag.copy_from_slice(computed_tag.as_slice());
		Ok(())
	}

	/// Encrypt `in_out` in place and return the 16-byte authentication tag.
	pub(crate) fn encrypt_in_place(
		&mut self,
		key_id: i64,
		key: &[u8],
		iv: &[u8; 12],
		in_out: &mut [u8],
	) -> Result<[u8; 16], aes_gcm::Error> {
		let cipher = self.cipher_for(key_id, key)?;
		let computed_tag = cipher.encrypt_in_place_detached(Nonce::from_slice(iv), b"", in_out)?;
		let mut tag = [0u8; 16];
		tag.copy_from_slice(computed_tag.as_slice());
		Ok(tag)
	}

	/// Decrypt `ciphertext` with `tag` into `out` (overwriting its contents while
	/// preserving capacity).
	pub(crate) fn decrypt_into(
		&mut self,
		key_id: i64,
		key: &[u8],
		iv: &[u8; 12],
		ciphertext: &[u8],
		tag: &[u8; 16],
		out: &mut Vec<u8>,
	) -> Result<(), aes_gcm::Error> {
		let cipher = self.cipher_for(key_id, key)?;
		out.clear();
		out.extend_from_slice(ciphertext);
		cipher.decrypt_in_place_detached(Nonce::from_slice(iv), b"", out, Tag::from_slice(tag))
	}
}

/// Reusable AES-128-CBC encryptor that caches the expanded `aes::Aes128` key schedule
/// across packets and writes PKCS#7-padded ciphertext into caller-provided buffers.
pub(crate) struct CachedAes128Cbc {
	cached_key_id: i64,
	cached_key: [u8; 16],
	cipher: Option<aes::Aes128>,
}

impl CachedAes128Cbc {
	pub(crate) fn new() -> Self {
		Self {
			cached_key_id: i64::MIN,
			cached_key: [0u8; 16],
			cipher: None,
		}
	}

	/// Return the cached `aes::Aes128` block cipher, regenerating the key schedule
	/// only when `key_id` or `key` changes.
	fn cipher_for(&mut self, key_id: i64, key: &[u8]) -> Result<&aes::Aes128, &'static str> {
		let key_arr: &[u8; 16] = match key.try_into() {
			Ok(arr) => arr,
			Err(_) => {
				self.cipher = None;
				return Err("Invalid CBC key length");
			},
		};

		if self.cipher.is_none() || self.cached_key_id != key_id || &self.cached_key != key_arr {
			let aes_key: &Array<u8, _> = key_arr.into();
			self.cipher = Some(aes::Aes128::new(aes_key));
			self.cached_key_id = key_id;
			self.cached_key = *key_arr;
		}

		Ok(self.cipher.as_ref().expect("cipher initialized above"))
	}

	/// Encrypt `data` with PKCS#7 padding into `out`, returning the number of ciphertext bytes written.
	pub(crate) fn encrypt_into_slice(
		&mut self,
		key_id: i64,
		key: &[u8],
		iv: &[u8; 16],
		data: &[u8],
		out: &mut [u8],
	) -> Result<usize, &'static str> {
		let pad_len = 16 - (data.len() % 16);
		let out_len = data.len() + pad_len;
		if out.len() < out_len {
			return Err("Buffer too small for CBC encryption");
		}

		let cipher = self.cipher_for(key_id, key)?.clone();
		let iv_arr: &Array<u8, _> = iv.into();
		let encryptor = cbc::Encryptor::inner_iv_init(cipher, iv_arr);

		out[..data.len()].copy_from_slice(data);
		let ct = encryptor
			.encrypt_padded::<Pkcs7>(&mut out[..out_len], data.len())
			.map_err(|_| "Buffer too small for CBC encryption")?;
		Ok(ct.len())
	}

	/// Encrypt `data` with PKCS#7 padding into `out` (reusing its capacity).
	#[cfg(test)]
	pub(crate) fn encrypt_into_vec(
		&mut self,
		key_id: i64,
		key: &[u8],
		iv: &[u8; 16],
		data: &[u8],
		out: &mut Vec<u8>,
	) -> Result<(), &'static str> {
		let pad_len = 16 - (data.len() % 16);
		let out_len = data.len() + pad_len;
		out.resize(out_len, 0);
		let written = self.encrypt_into_slice(key_id, key, iv, data, out)?;
		out.truncate(written);
		Ok(())
	}
}

#[allow(dead_code)]
pub(crate) fn encrypt(plaintext: &[u8], key: &[u8], iv: &[u8], tag: &mut [u8]) -> Result<Vec<u8>, aes_gcm::Error> {
	let key = Key::<Aes128Gcm>::from_slice(key);
	let nonce = Nonce::from_slice(iv);
	let cipher = Aes128Gcm::new(key);

	// In OpenSSL, encrypting with GCM returns ciphertext usually without tag appended if you use `tag()` to retrieve it separate.
	// aes-gcm crate append tag to ciphertext.
	let mut ciphertext = cipher.encrypt(nonce, plaintext)?;

	// Split tag from ciphertext
	let tag_len = 16;
	let len = ciphertext.len();
	if len < tag_len {
		return Err(aes_gcm::Error);
	}
	let actual_ciphertext_len = len - tag_len;

	tag.copy_from_slice(&ciphertext[actual_ciphertext_len..]);
	ciphertext.truncate(actual_ciphertext_len);

	Ok(ciphertext)
}

#[allow(dead_code)]
pub(crate) fn decrypt(ciphertext: &[u8], key: &[u8], iv: &[u8], tag: &[u8]) -> Result<Vec<u8>, aes_gcm::Error> {
	let key = Key::<Aes128Gcm>::from_slice(key);
	let nonce = Nonce::from_slice(iv);
	let cipher = Aes128Gcm::new(key);

	// Append tag to ciphertext for aes-gcm crate
	let mut payload = Vec::with_capacity(ciphertext.len() + tag.len());
	payload.extend_from_slice(ciphertext);
	payload.extend_from_slice(tag);

	cipher.decrypt(nonce, payload.as_ref())
}

#[allow(dead_code)]
pub(crate) fn encrypt_cbc(data: &[u8], key: &[u8], iv: &[u8]) -> Result<Vec<u8>, String> {
	let key: &Array<u8, _> = key.try_into().map_err(|_| "Invalid CBC key length")?;
	let iv: &Array<u8, _> = iv.try_into().map_err(|_| "Invalid CBC IV length")?;

	let cipher = cbc::Encryptor::<aes::Aes128>::new(key, iv);

	let pad_len = 16 - (data.len() % 16);
	let mut buffer = vec![0u8; data.len() + pad_len];
	buffer[..data.len()].copy_from_slice(data);

	let ct = cipher
		.encrypt_padded::<Pkcs7>(&mut buffer, data.len())
		.map_err(|_| "Buffer too small for CBC encryption")?;
	Ok(ct.to_vec())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::SessionKeyData;
	use tokio::sync::watch;

	#[test]
	fn cached_aes_gcm_matches_legacy_and_regenerates_on_key_rotation() {
		let key1 = [0x11u8; 16];
		let key2 = [0x22u8; 16];
		let (keys_tx, keys_rx) = watch::channel(SessionKeyData {
			remote_input_key: key1.to_vec(),
			remote_input_key_id: 1,
		});

		let mut cached = CachedAes128Gcm::new();
		let mut ct_buf = Vec::new();
		let mut pt_buf = Vec::new();
		let iv1 = [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, b'H', b'C'];
		let plaintext = b"moonshine control payload";

		// First key via keys_rx.
		{
			let keys = keys_rx.borrow();
			let mut cached_tag = [0u8; 16];
			cached
				.encrypt_into(
					keys.remote_input_key_id,
					&keys.remote_input_key,
					&iv1,
					plaintext,
					&mut ct_buf,
					&mut cached_tag,
				)
				.unwrap();

			let mut legacy_tag = [0u8; 16];
			let legacy_ct = encrypt(plaintext, &keys.remote_input_key, &iv1, &mut legacy_tag).unwrap();
			assert_eq!(ct_buf, legacy_ct);
			assert_eq!(cached_tag, legacy_tag);

			// Also verify encrypt_in_place produces byte-identical output.
			let mut in_place_buf = plaintext.to_vec();
			let in_place_tag = cached
				.encrypt_in_place(
					keys.remote_input_key_id,
					&keys.remote_input_key,
					&iv1,
					&mut in_place_buf,
				)
				.unwrap();
			assert_eq!(in_place_buf, legacy_ct);
			assert_eq!(in_place_tag, legacy_tag);

			// Verify cached decrypt matches legacy decrypt.
			cached
				.decrypt_into(
					keys.remote_input_key_id,
					&keys.remote_input_key,
					&iv1,
					&ct_buf,
					&cached_tag,
					&mut pt_buf,
				)
				.unwrap();
			let legacy_pt = decrypt(&legacy_ct, &keys.remote_input_key, &iv1, &legacy_tag).unwrap();
			assert_eq!(pt_buf, legacy_pt);
			assert_eq!(pt_buf, plaintext);
		}

		// Rotate key via keys_rx and verify the cached cipher regenerates its key schedule.
		keys_tx
			.send(SessionKeyData {
				remote_input_key: key2.to_vec(),
				remote_input_key_id: 2,
			})
			.unwrap();

		let iv2 = [2, 0, 0, 0, 0, 0, 0, 0, 0, 0, b'H', b'C'];
		{
			let keys = keys_rx.borrow();
			let mut cached_tag = [0u8; 16];
			cached
				.encrypt_into(
					keys.remote_input_key_id,
					&keys.remote_input_key,
					&iv2,
					plaintext,
					&mut ct_buf,
					&mut cached_tag,
				)
				.unwrap();

			let mut legacy_tag = [0u8; 16];
			let legacy_ct = encrypt(plaintext, &keys.remote_input_key, &iv2, &mut legacy_tag).unwrap();
			assert_eq!(ct_buf, legacy_ct);
			assert_eq!(cached_tag, legacy_tag);

			// Ciphertext under key2 must fail decryption under key1.
			assert!(decrypt(&ct_buf, &key1, &iv2, &cached_tag).is_err());

			cached
				.decrypt_into(
					keys.remote_input_key_id,
					&keys.remote_input_key,
					&iv2,
					&ct_buf,
					&cached_tag,
					&mut pt_buf,
				)
				.unwrap();
			assert_eq!(pt_buf, plaintext);
		}
	}

	#[test]
	fn cached_aes_cbc_matches_legacy_and_regenerates_on_key_rotation() {
		let key1 = [0xAAu8; 16];
		let key2 = [0xBBu8; 16];
		let (keys_tx, keys_rx) = watch::channel(SessionKeyData {
			remote_input_key: key1.to_vec(),
			remote_input_key_id: 100,
		});

		let mut cached = CachedAes128Cbc::new();
		let mut out_buf = Vec::new();
		let iv1 = [0, 0, 0, 100, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

		// Test multiple payload lengths including block-aligned (16, 32) and unaligned (0, 7, 15, 17).
		for len in [0usize, 7, 15, 16, 17, 32, 120] {
			let data: Vec<u8> = (0..len).map(|i| (i * 37) as u8).collect();
			let keys = keys_rx.borrow();
			cached
				.encrypt_into_vec(
					keys.remote_input_key_id,
					&keys.remote_input_key,
					&iv1,
					&data,
					&mut out_buf,
				)
				.unwrap();
			let legacy = encrypt_cbc(&data, &keys.remote_input_key, &iv1).unwrap();
			assert_eq!(out_buf, legacy, "mismatch for len={len}");
		}

		// Rotate key via keys_rx and verify key schedule regeneration.
		keys_tx
			.send(SessionKeyData {
				remote_input_key: key2.to_vec(),
				remote_input_key_id: 200,
			})
			.unwrap();

		let data = b"opus audio frame payload 200hz";
		let iv2 = [0, 0, 0, 200, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
		let keys = keys_rx.borrow();
		cached
			.encrypt_into_vec(
				keys.remote_input_key_id,
				&keys.remote_input_key,
				&iv2,
				data,
				&mut out_buf,
			)
			.unwrap();
		let legacy_key2 = encrypt_cbc(data, &key2, &iv2).unwrap();
		let legacy_key1 = encrypt_cbc(data, &key1, &iv2).unwrap();
		assert_eq!(out_buf, legacy_key2);
		assert_ne!(out_buf, legacy_key1);
	}
}
