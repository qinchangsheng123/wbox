//! 插件包签名验证（v0.9.2）。
//!
//! 公钥固化在内核；私钥只留在签发机 tools/minisign.key（.gitignore 排除）。
//! 包内 plugin.json 的 `signature` 字段是 minisign 文本格式，签名为入口 DLL 的
//! 原始字节（默认 blake2b-512 预哈希模式，minisign-verify::verify 第三参数 false）。
//! 验签失败一律拒载，守护空核继续跑，坏 DLL 不进进程。

use minisign_verify::{PublicKey, Signature};

/// tools/minisign.key 对应的 Ed25519 公钥（minisign 文本 base64）
pub const PLUGIN_PUBKEY_B64: &str = "RUTX3JrnaUZra2gIVW+P+PzmfYfg9hS0Ipha+gXITCXp7YrKAfSp+iy4";

/// 验入口 DLL 原始字节；Err 文案直接进插件事件日志。
pub fn verify_dll(data: &[u8], signature: &str) -> Result<(), String> {
    let pk = PublicKey::from_base64(PLUGIN_PUBKEY_B64)
        .map_err(|e| format!("内置公钥损坏: {}", e))?;
    let sig = Signature::decode(signature).map_err(|e| format!("签名格式错误: {}", e))?;
    pk.verify(data, &sig, false).map_err(|e| format!("验签失败: {}", e))
}

/// 公钥指纹：内置公钥 base64 文本的 sha256（hex 64 字符）。
/// P1 校验链绑定用：release.json 的 pubkey_fingerprint 与此不一致直接拒绝
/// （防私钥泄露后被诱导换钥——公钥变更必须走显式版本发布）。
/// 注：wbox_installer 经 `#[path]` 复用本模块并实际调用；root bin 编译时不走该调用，
/// 因此保留 `allow(dead_code)`（属于跨目标复用，不是废弃代码）。
#[allow(dead_code)]
pub fn pubkey_fingerprint() -> String {
    sha256_hex(PLUGIN_PUBKEY_B64.as_bytes())
}

/// 同上：root bin 由 pubkey_fingerprint 与 plugins_loader 复用，wbox_installer 亦复用。
#[allow(dead_code)]
pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let d = Sha256::digest(data);
    let mut s = String::with_capacity(64);
    for b in d {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

#[cfg(test)]
pub const UNIT_PAYLOAD: &[u8] = b"wbox-fake-dll-payload";

#[cfg(test)]
pub const UNIT_SIG: &str = concat!(
    "untrusted comment: WBOX-RS plugin signature\n",
    "RUTX3JrnaUZrayS+XnxrM0NWZLsuE2ZAZuj8HWTTzx4L399NtmJzuNATXsEoL4jHo0N6mYrXYX2ZoGg5YgDxvUlE/XiAGc1kuAA=\n",
    "trusted comment: unit-test\n",
    "3IrUfqyocTOJvkv/tXLm9WwCAXb68mqiHaafPe9ZJgTZs+G5v0yK5wT8JKNihlAkcnHW4/GOcS0HlohQkywLBA==\n",
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_signature_passes() {
        verify_dll(UNIT_PAYLOAD, UNIT_SIG).expect("正确签名必须验过");
    }

    #[test]
    fn tampered_payload_is_rejected() {
        let mut data = UNIT_PAYLOAD.to_vec();
        data[0] ^= 0x01;
        assert!(verify_dll(&data, UNIT_SIG).is_err(), "篡改字节必须拒载");
    }

    #[test]
    fn malformed_signature_is_rejected() {
        assert!(verify_dll(UNIT_PAYLOAD, "garbage").is_err(), "坏签名必须拒载");
    }
}
