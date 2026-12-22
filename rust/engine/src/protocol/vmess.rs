use std::future::Future;
use std::io;
use std::pin::Pin;
use std::time::{SystemTime, UNIX_EPOCH};

use aes::cipher::{BlockEncrypt, KeyInit as AesKeyInit};
use aes_gcm::Aes128Gcm;
use aes_gcm::aead::{Aead, Payload};
use chacha20poly1305::ChaCha20Poly1305;
use hmac::{Hmac, Mac};
use md5::{Digest as Md5Digest, Md5};
use rand::{Rng, RngCore};
use sha2::{Digest, Sha256};
use sha3::Shake128;
use sha3::digest::{ExtendableOutput, Update, XofReader};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::network;
use crate::parse::{Params, Profile, VmessParams};
use crate::stream::{Datagram, Stream};
use crate::transport::{DialTls, connect_tcp_transport};
use crate::wire::encode_vmess_addr;

const VERSION: u8 = 1;
const CMD_TCP: u8 = 1;
const CMD_UDP: u8 = 2;

const SEC_AES: u8 = 3;
const SEC_CHACHA: u8 = 4;
const SEC_NONE: u8 = 5;

const OPT_CHUNK_STREAM: u8 = 1;
const OPT_CHUNK_MASKING: u8 = 4;

const SALT_KDF: &[u8] = b"VMess AEAD KDF";
const SALT_AUTH_ID: &[u8] = b"AES Auth ID Encryption";
const SALT_HEADER_KEY: &[u8] = b"VMess Header AEAD Key";
const SALT_HEADER_IV: &[u8] = b"VMess Header AEAD Nonce";
const SALT_LENGTH_KEY: &[u8] = b"VMess Header AEAD Key_Length";
const SALT_LENGTH_IV: &[u8] = b"VMess Header AEAD Nonce_Length";
const SALT_RESP_LEN_KEY: &[u8] = b"AEAD Resp Header Len Key";
const SALT_RESP_LEN_IV: &[u8] = b"AEAD Resp Header Len IV";
const SALT_RESP_KEY: &[u8] = b"AEAD Resp Header Key";
const SALT_RESP_IV: &[u8] = b"AEAD Resp Header IV";

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("hmac accepts any key length");
    Mac::update(&mut mac, data);
    let out = mac.finalize().into_bytes();
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&out);
    arr
}

/// VMess AEAD KDF: nested HMAC-SHA256 where each layer's key is a constant
/// and the hash function is the previous HMAC construction.
fn eval_kdf_layers(keys: &[&[u8]], data: &[u8]) -> [u8; 32] {
    if keys.len() == 1 {
        return hmac_sha256(keys[0], data);
    }
    let last = keys[keys.len() - 1];
    let rest = &keys[..keys.len() - 1];
    // Normalize the key with the underlying hash function (HMAC output size 32,
    // block size 64).
    let normalized: Vec<u8> = if last.len() > 64 {
        let h = eval_kdf_layers(rest, last);
        h.to_vec()
    } else {
        last.to_vec()
    };
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for (i, b) in normalized.iter().enumerate().take(64) {
        ipad[i] ^= b;
        opad[i] ^= b;
    }
    let mut inner_in = Vec::with_capacity(64 + data.len());
    inner_in.extend_from_slice(&ipad);
    inner_in.extend_from_slice(data);
    let inner = eval_kdf_layers(rest, &inner_in);
    let mut outer_in = Vec::with_capacity(64 + 32);
    outer_in.extend_from_slice(&opad);
    outer_in.extend_from_slice(&inner);
    eval_kdf_layers(rest, &outer_in)
}

/// Public KDF used by VMess AEAD.
pub fn vmess_kdf(key: &[u8], salt: &[u8], path: &[&[u8]]) -> [u8; 32] {
    let mut keys: Vec<&[u8]> = Vec::with_capacity(2 + path.len());
    keys.push(SALT_KDF);
    keys.push(salt);
    keys.extend_from_slice(path);
    eval_kdf_layers(&keys, key)
}

fn vmess_key(uuid: &str) -> io::Result<[u8; 16]> {
    let parsed = uuid::Uuid::parse_str(uuid)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "vmess: invalid UUID"))?;
    let mut md5 = Md5::new();
    <Md5 as Digest>::update(&mut md5, parsed.as_bytes());
    <Md5 as Digest>::update(&mut md5, b"c48619fe-8f02-49e0-b9e9-edf763e17e21");
    let out = md5.finalize();
    let mut key = [0u8; 16];
    key.copy_from_slice(&out);
    Ok(key)
}

fn fnv1a32(data: &[u8]) -> u32 {
    let mut h: u32 = 2166136261;
    for b in data {
        h ^= *b as u32;
        h = h.wrapping_mul(16777619);
    }
    h
}

fn auth_id(key: &[u8; 16], unix_secs: u64) -> [u8; 16] {
    let mut buf = [0u8; 16];
    buf[0..8].copy_from_slice(&unix_secs.to_be_bytes());
    rand::thread_rng().fill_bytes(&mut buf[8..12]);
    let checksum = crc32fast::hash(&buf[..12]);
    buf[12..16].copy_from_slice(&checksum.to_be_bytes());
    let kdf = vmess_kdf(key, SALT_AUTH_ID, &[]);
    let cipher = aes::Aes128::new_from_slice(&kdf[..16]).expect("aes key length");
    let mut block = aes::cipher::generic_array::GenericArray::clone_from_slice(&buf);
    cipher.encrypt_block(&mut block);
    let mut out = [0u8; 16];
    out.copy_from_slice(&block);
    out
}

fn aead_key_nonce(
    base_key: &[u8],
    salt_key: &[u8],
    salt_iv: &[u8],
    auth_id: &[u8],
    conn_nonce: &[u8],
) -> ([u8; 16], [u8; 12]) {
    let k = vmess_kdf(base_key, salt_key, &[auth_id, conn_nonce]);
    let iv = vmess_kdf(base_key, salt_iv, &[auth_id, conn_nonce]);
    let mut key = [0u8; 16];
    let mut nonce = [0u8; 12];
    key.copy_from_slice(&k[..16]);
    nonce.copy_from_slice(&iv[..12]);
    (key, nonce)
}

fn seal_aes(key: &[u8; 16], nonce: &[u8; 12], plaintext: &[u8], aad: &[u8]) -> io::Result<Vec<u8>> {
    let cipher = Aes128Gcm::new_from_slice(key).map_err(|e| io::Error::other(e.to_string()))?;
    cipher
        .encrypt(
            nonce.into(),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| io::Error::other("vmess: aead seal failed"))
}

fn open_aes(
    key: &[u8; 16],
    nonce: &[u8; 12],
    ciphertext: &[u8],
    aad: &[u8],
) -> io::Result<Vec<u8>> {
    let cipher = Aes128Gcm::new_from_slice(key).map_err(|e| io::Error::other(e.to_string()))?;
    cipher
        .decrypt(
            nonce.into(),
            Payload {
                msg: ciphertext,
                aad,
            },
        )
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "vmess: aead open failed"))
}

/// Build the VMess request handshake bytes plus request crypto state.
struct Handshake {
    bytes: Vec<u8>,
    request_key: [u8; 16],
    request_nonce: [u8; 16],
    security: u8,
    option: u8,
}

fn security_byte(encryption: &str, tls_enabled: bool) -> io::Result<u8> {
    match encryption {
        "" | "auto" => {
            let _ = tls_enabled;
            Ok(SEC_AES)
        }
        "aes-128-gcm" => Ok(SEC_AES),
        "chacha20-poly1305" => Ok(SEC_CHACHA),
        "none" | "zero" => Ok(SEC_NONE),
        "aes-128-cfb" => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "vmess: legacy aes-128-cfb security is not supported",
        )),
        other => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("vmess: unsupported security type {other}"),
        )),
    }
}

fn build_handshake(
    params: &VmessParams,
    host: &str,
    port: u16,
    udp: bool,
) -> io::Result<Handshake> {
    if params.alter_id != 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "vmess: legacy alterId={} is not supported (only AEAD alterId=0)",
                params.alter_id
            ),
        ));
    }
    let key = vmess_key(&params.uuid)?;
    let security = security_byte(
        &params.encryption,
        params.security == crate::parse::Security::Tls,
    )?;
    let option = match security {
        SEC_AES | SEC_CHACHA => OPT_CHUNK_STREAM | OPT_CHUNK_MASKING,
        _ => {
            if udp {
                OPT_CHUNK_STREAM
            } else {
                0
            }
        }
    };
    let mut request_key = [0u8; 16];
    let mut request_nonce = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut request_key);
    rand::thread_rng().fill_bytes(&mut request_nonce);
    let response_header_byte: u8 = rand::random();

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let auth = auth_id(&key, now);
    let mut conn_nonce = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut conn_nonce);

    let padding_len = rand::thread_rng().gen_range(0..16u8) as usize;
    let mut header = Vec::with_capacity(64 + padding_len);
    header.push(VERSION);
    header.extend_from_slice(&request_nonce);
    header.extend_from_slice(&request_key);
    header.push(response_header_byte);
    header.push(option);
    header.push((padding_len as u8) << 4 | security);
    header.push(0);
    header.push(if udp { CMD_UDP } else { CMD_TCP });
    header.extend_from_slice(&encode_vmess_addr(host, port)?);
    if padding_len > 0 {
        let mut pad = vec![0u8; padding_len];
        rand::thread_rng().fill_bytes(&mut pad);
        header.extend_from_slice(&pad);
    }
    let hash = fnv1a32(&header);
    header.extend_from_slice(&hash.to_be_bytes());

    let header_len = header.len() as u16;
    let (lk, ln) = aead_key_nonce(&key, SALT_LENGTH_KEY, SALT_LENGTH_IV, &auth, &conn_nonce);
    let sealed_len = seal_aes(&lk, &ln, &header_len.to_be_bytes(), &auth)?;
    let (hk, hn) = aead_key_nonce(&key, SALT_HEADER_KEY, SALT_HEADER_IV, &auth, &conn_nonce);
    let sealed_header = seal_aes(&hk, &hn, &header, &auth)?;

    let mut bytes = Vec::with_capacity(16 + 18 + 8 + sealed_header.len());
    bytes.extend_from_slice(&auth);
    bytes.extend_from_slice(&sealed_len);
    bytes.extend_from_slice(&conn_nonce);
    bytes.extend_from_slice(&sealed_header);
    Ok(Handshake {
        bytes,
        request_key,
        request_nonce,
        security,
        option,
    })
}

fn response_keys(request_key: &[u8; 16], request_nonce: &[u8; 16]) -> ([u8; 16], [u8; 16]) {
    let rk = Sha256::digest(request_key);
    let rn = Sha256::digest(request_nonce);
    let mut key = [0u8; 16];
    let mut nonce = [0u8; 16];
    key.copy_from_slice(&rk[..16]);
    nonce.copy_from_slice(&rn[..16]);
    (key, nonce)
}

fn make_nonce(base: &[u8; 16], count: u16) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[..2].copy_from_slice(&count.to_be_bytes());
    nonce[2..12].copy_from_slice(&base[2..12]);
    nonce
}

fn chacha_key(base: &[u8; 16]) -> [u8; 32] {
    let first = Md5::digest(base.as_slice());
    let second = Md5::digest(&first[..16]);
    let mut key = [0u8; 32];
    key[..16].copy_from_slice(&first);
    key[16..].copy_from_slice(&second);
    key
}

enum AeadCipher {
    Aes(Box<Aes128Gcm>),
    Chacha(ChaCha20Poly1305),
    None,
}

struct RecordCipher {
    option: u8,
    cipher: AeadCipher,
    nonce: [u8; 16],
    counter: u16,
    mask: Option<Box<<Shake128 as ExtendableOutput>::Reader>>,
}

impl RecordCipher {
    fn new(security: u8, option: u8, key: &[u8; 16], nonce: &[u8; 16]) -> io::Result<Self> {
        let cipher = match security {
            SEC_AES => AeadCipher::Aes(Box::new(
                Aes128Gcm::new_from_slice(key).map_err(|e| io::Error::other(e.to_string()))?,
            )),
            SEC_CHACHA => AeadCipher::Chacha(
                ChaCha20Poly1305::new_from_slice(&chacha_key(key))
                    .map_err(|e| io::Error::other(e.to_string()))?,
            ),
            _ => AeadCipher::None,
        };
        let mask = if option & OPT_CHUNK_MASKING != 0 {
            let mut h = Shake128::default();
            h.update(nonce);
            Some(Box::new(h.finalize_xof()))
        } else {
            None
        };
        Ok(Self {
            option,
            cipher,
            nonce: *nonce,
            counter: 0,
            mask,
        })
    }

    fn read_mask(&mut self) -> u16 {
        if let Some(mask) = self.mask.as_mut() {
            let mut b = [0u8; 2];
            mask.read(&mut b);
            u16::from_be_bytes(b)
        } else {
            0
        }
    }

    fn encrypt(&mut self, plaintext: &[u8]) -> io::Result<Vec<u8>> {
        let chunk_stream = self.option & OPT_CHUNK_STREAM != 0;
        if !chunk_stream {
            return Ok(plaintext.to_vec());
        }
        let ciphertext = match &self.cipher {
            AeadCipher::Aes(c) => {
                let nonce = make_nonce(&self.nonce, self.counter);
                self.counter = self.counter.wrapping_add(1);
                c.encrypt(
                    (&nonce).into(),
                    Payload {
                        msg: plaintext,
                        aad: &[],
                    },
                )
                .map_err(|_| io::Error::other("vmess: encrypt failed"))?
            }
            AeadCipher::Chacha(c) => {
                let nonce = make_nonce(&self.nonce, self.counter);
                self.counter = self.counter.wrapping_add(1);
                c.encrypt(
                    (&nonce).into(),
                    Payload {
                        msg: plaintext,
                        aad: &[],
                    },
                )
                .map_err(|_| io::Error::other("vmess: encrypt failed"))?
            }
            AeadCipher::None => plaintext.to_vec(),
        };
        if ciphertext.len() > u16::MAX as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "vmess: chunk too large",
            ));
        }
        let mask = self.read_mask();
        let sent_len = (ciphertext.len() as u16) ^ mask;
        let mut out = Vec::with_capacity(2 + ciphertext.len());
        out.extend_from_slice(&sent_len.to_be_bytes());
        out.extend_from_slice(&ciphertext);
        Ok(out)
    }

    fn decrypt_chunk(&mut self, ciphertext: Vec<u8>) -> io::Result<Vec<u8>> {
        match &self.cipher {
            AeadCipher::Aes(c) => {
                let nonce = make_nonce(&self.nonce, self.counter);
                self.counter = self.counter.wrapping_add(1);
                c.decrypt(
                    (&nonce).into(),
                    Payload {
                        msg: &ciphertext,
                        aad: &[],
                    },
                )
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "vmess: decrypt failed"))
            }
            AeadCipher::Chacha(c) => {
                let nonce = make_nonce(&self.nonce, self.counter);
                self.counter = self.counter.wrapping_add(1);
                c.decrypt(
                    (&nonce).into(),
                    Payload {
                        msg: &ciphertext,
                        aad: &[],
                    },
                )
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "vmess: decrypt failed"))
            }
            AeadCipher::None => Ok(ciphertext),
        }
    }

    fn is_chunk_stream(&self) -> bool {
        self.option & OPT_CHUNK_STREAM != 0
    }

    async fn read_record<R: AsyncReadExt + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> io::Result<Vec<u8>> {
        if !self.is_chunk_stream() {
            let mut buf = vec![0u8; 16 * 1024];
            let n = reader.read(&mut buf).await?;
            buf.truncate(n);
            return Ok(buf);
        }
        let mut len_buf = [0u8; 2];
        reader.read_exact(&mut len_buf).await?;
        let mask = self.read_mask();
        let len = u16::from_be_bytes(len_buf) ^ mask;
        let mut data = vec![0u8; len as usize];
        reader.read_exact(&mut data).await?;
        self.decrypt_chunk(data)
    }
}

async fn read_response_header<R: AsyncReadExt + Unpin>(
    reader: &mut R,
    request_key: &[u8; 16],
    request_nonce: &[u8; 16],
) -> io::Result<()> {
    let (response_key, response_nonce) = response_keys(request_key, request_nonce);
    let lk = vmess_kdf(&response_key, SALT_RESP_LEN_KEY, &[]);
    let ln = vmess_kdf(&response_nonce, SALT_RESP_LEN_IV, &[]);
    let mut len_key = [0u8; 16];
    let mut len_nonce = [0u8; 12];
    len_key.copy_from_slice(&lk[..16]);
    len_nonce.copy_from_slice(&ln[..12]);
    let mut len_cipher = [0u8; 18];
    reader.read_exact(&mut len_cipher).await?;
    let len_plain = open_aes(&len_key, &len_nonce, &len_cipher, &[])?;
    if len_plain.len() != 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "vmess: bad response header length",
        ));
    }
    let header_len = u16::from_be_bytes([len_plain[0], len_plain[1]]) as usize;
    if header_len > 4096 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "vmess: response header too large",
        ));
    }
    let hk = vmess_kdf(&response_key, SALT_RESP_KEY, &[]);
    let hn = vmess_kdf(&response_nonce, SALT_RESP_IV, &[]);
    let mut hkey = [0u8; 16];
    let mut hnonce = [0u8; 12];
    hkey.copy_from_slice(&hk[..16]);
    hnonce.copy_from_slice(&hn[..12]);
    let mut header_cipher = vec![0u8; header_len + 16];
    reader.read_exact(&mut header_cipher).await?;
    let _ = open_aes(&hkey, &hnonce, &header_cipher, &[])?;
    Ok(())
}

fn empty_reality() -> &'static crate::parse::RealityParams {
    static EMPTY: std::sync::OnceLock<crate::parse::RealityParams> = std::sync::OnceLock::new();
    EMPTY.get_or_init(crate::parse::RealityParams::default)
}

fn dial_tls_for(params: &VmessParams) -> DialTls<'_> {
    DialTls {
        security: params.security,
        tls: &params.tls,
        reality: empty_reality(),
    }
}

pub async fn connect_profile(
    profile: &Profile,
    host: &str,
    port: u16,
) -> io::Result<Box<dyn Stream>> {
    let Params::Vmess(params) = &profile.params else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "vmess: profile is not VMess",
        ));
    };
    let hs = build_handshake(params, host, port, false)?;
    let generation = network::network_generation();
    let mut stream = connect_tcp_transport(
        &params.host,
        params.port,
        Some(dial_tls_for(params)),
        Some(&params.transport),
    )
    .await?;
    stream.write_all(&hs.bytes).await?;
    stream.flush().await?;
    if network::network_generation() != generation {
        return Err(network::stale_connection_error());
    }
    let (response_key, response_nonce) = response_keys(&hs.request_key, &hs.request_nonce);
    let request_key = hs.request_key;
    let request_nonce = hs.request_nonce;
    let writer = RecordCipher::new(hs.security, hs.option, &request_key, &request_nonce)?;
    let reader_cipher = RecordCipher::new(hs.security, hs.option, &response_key, &response_nonce)?;

    let boxed = spawn_bridge_stream(stream, writer, reader_cipher, request_key, request_nonce);
    Ok(boxed)
}

fn spawn_bridge_stream(
    stream: Box<dyn Stream>,
    mut writer: RecordCipher,
    mut reader_cipher: RecordCipher,
    request_key: [u8; 16],
    request_nonce: [u8; 16],
) -> Box<dyn Stream> {
    use crate::transport::pipe::pipe_pair;
    let (mut read_half, mut write_half) = tokio::io::split(stream);
    let (io_pipe, mut upload_rx, mut download_tx, err) = pipe_pair(256 * 1024);

    let upload_err = err.clone();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 15_000];
        loop {
            match upload_rx.read(&mut buf).await {
                Ok(0) => {
                    let _ = write_half.shutdown().await;
                    break;
                }
                Ok(n) => {
                    let res: io::Result<()> = async {
                        let record = writer.encrypt(&buf[..n])?;
                        write_half.write_all(&record).await?;
                        write_half.flush().await
                    }
                    .await;
                    if let Err(e) = res {
                        upload_err.set(&e);
                        break;
                    }
                }
                Err(e) => {
                    upload_err.set(&e);
                    break;
                }
            }
        }
    });

    let download_err = err.clone();
    tokio::spawn(async move {
        let res: io::Result<()> = async {
            read_response_header(&mut read_half, &request_key, &request_nonce).await?;
            loop {
                let data = reader_cipher.read_record(&mut read_half).await?;
                if data.is_empty() {
                    if reader_cipher.is_chunk_stream() {
                        // Empty record is not expected for TCP data; continue.
                        continue;
                    }
                    break;
                }
                download_tx.write_all(&data).await?;
            }
            Ok(())
        }
        .await;
        if let Err(e) = res {
            download_err.set(&e);
        }
        let _ = download_tx.shutdown().await;
    });
    Box::new(io_pipe)
}

struct VmessDatagram {
    stream: Box<dyn Stream>,
    writer: RecordCipher,
    reader: RecordCipher,
    request_key: [u8; 16],
    request_nonce: [u8; 16],
    header_pending: bool,
}

impl VmessDatagram {
    async fn ensure_header(&mut self) -> io::Result<()> {
        if !self.header_pending {
            return Ok(());
        }
        let reader = &mut self.stream;
        // read_response_header works on AsyncReadExt; Box<dyn Stream> doesn't
        // implement AsyncReadExt directly so wrap via a helper split.
        let mut pre = Vec::new();
        let (response_key, response_nonce) = response_keys(&self.request_key, &self.request_nonce);
        let lk = vmess_kdf(&response_key, SALT_RESP_LEN_KEY, &[]);
        let ln = vmess_kdf(&response_nonce, SALT_RESP_LEN_IV, &[]);
        let mut len_key = [0u8; 16];
        let mut len_nonce = [0u8; 12];
        len_key.copy_from_slice(&lk[..16]);
        len_nonce.copy_from_slice(&ln[..12]);
        let mut len_cipher = [0u8; 18];
        read_exact_stream(reader, &mut len_cipher, &mut pre).await?;
        let len_plain = open_aes(&len_key, &len_nonce, &len_cipher, &[])?;
        let header_len = u16::from_be_bytes([len_plain[0], len_plain[1]]) as usize;
        let hk = vmess_kdf(&response_key, SALT_RESP_KEY, &[]);
        let hn = vmess_kdf(&response_nonce, SALT_RESP_IV, &[]);
        let mut hkey = [0u8; 16];
        let mut hnonce = [0u8; 12];
        hkey.copy_from_slice(&hk[..16]);
        hnonce.copy_from_slice(&hn[..12]);
        let mut header_cipher = vec![0u8; header_len + 16];
        read_exact_stream(reader, &mut header_cipher, &mut pre).await?;
        let _ = open_aes(&hkey, &hnonce, &header_cipher, &[])?;
        self.header_pending = false;
        Ok(())
    }
}

async fn read_exact_stream(
    stream: &mut Box<dyn Stream>,
    buf: &mut [u8],
    _scratch: &mut Vec<u8>,
) -> io::Result<()> {
    stream.read_exact(buf).await?;
    Ok(())
}

impl Datagram for VmessDatagram {
    fn send<'a>(
        &'a mut self,
        data: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let record = self.writer.encrypt(data)?;
            self.stream.write_all(&record).await?;
            self.stream.flush().await
        })
    }

    fn recv<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send + 'a>> {
        Box::pin(async move {
            self.ensure_header().await?;
            let mut reader = &mut self.stream;
            self.reader.read_record(&mut reader).await
        })
    }
}

pub async fn connect_udp(
    profile: &Profile,
    host: &str,
    port: u16,
) -> io::Result<Box<dyn Datagram>> {
    let Params::Vmess(params) = &profile.params else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "vmess: profile is not VMess",
        ));
    };
    let hs = build_handshake(params, host, port, true)?;
    let mut stream = connect_tcp_transport(
        &params.host,
        params.port,
        Some(dial_tls_for(params)),
        Some(&params.transport),
    )
    .await?;
    stream.write_all(&hs.bytes).await?;
    stream.flush().await?;
    let (response_key, response_nonce) = response_keys(&hs.request_key, &hs.request_nonce);
    let writer = RecordCipher::new(hs.security, hs.option, &hs.request_key, &hs.request_nonce)?;
    let reader = RecordCipher::new(hs.security, hs.option, &response_key, &response_nonce)?;
    Ok(Box::new(VmessDatagram {
        stream,
        writer,
        reader,
        request_key: hs.request_key,
        request_nonce: hs.request_nonce,
        header_pending: true,
    }))
}
