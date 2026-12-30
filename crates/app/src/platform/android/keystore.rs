use anyhow::Result;
use jni::objects::{JByteArray, JValue};
use zeroize::Zeroizing;

pub(super) fn transform(input: &[u8], encrypt: bool) -> Result<Zeroizing<Vec<u8>>> {
    super::device(|env, device| {
        let source = env.byte_array_from_slice(input)?;
        let result = env
            .call_method(
                device,
                "transformIdentity",
                "([BZ)[B",
                &[JValue::Object(&source), JValue::Bool(encrypt.into())],
            )?
            .l()?;
        let output = JByteArray::from(result);
        let bytes = Zeroizing::new(env.convert_byte_array(&output)?);
        // Kotlin clears plaintext sent for encryption. Clear the decrypted
        // Java byte array as soon as ownership has crossed back to Rust.
        if !encrypt {
            env.set_byte_array_region(&output, 0, &vec![0; bytes.len()])?;
        }
        Ok(bytes)
    })
}
