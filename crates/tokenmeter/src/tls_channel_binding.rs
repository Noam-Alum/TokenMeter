use std::io;

use ring::digest;
use rustls_pki_types::{CertificateDer, pem::PemObject};
use x509_cert::{Certificate, der::Decode};

/// GSSAPI application data for RFC 5929's tls-server-end-point binding.
pub(crate) fn from_pem(chain: &[u8]) -> io::Result<Vec<u8>> {
    let leaf = CertificateDer::from_pem_slice(chain).map_err(invalid_certificate)?;
    let cert = Certificate::from_der(&leaf).map_err(invalid_certificate)?;
    let signature = cert.signature_algorithm.oid.to_string();
    let algorithm = match signature.as_str() {
        // RSA with MD5, SHA-1, or SHA-256, and ECDSA with SHA-1 or SHA-256.
        // RFC 5929 substitutes SHA-256 when the signature uses MD5 or SHA-1.
        "1.2.840.113549.1.1.4"
        | "1.2.840.113549.1.1.5"
        | "1.2.840.113549.1.1.11"
        | "1.2.840.10045.4.1"
        | "1.2.840.10045.4.3.2" => &digest::SHA256,
        "1.2.840.113549.1.1.12" | "1.2.840.10045.4.3.3" => &digest::SHA384,
        "1.2.840.113549.1.1.13" | "1.2.840.10045.4.3.4" => &digest::SHA512,
        _ => {
            return Err(invalid_certificate(format!(
                "signature algorithm {signature} is unsupported for TLS channel binding; use an RSA PKCS#1 or ECDSA certificate signed with SHA-256, SHA-384, or SHA-512"
            )));
        }
    };
    let mut binding = b"tls-server-end-point:".to_vec();
    binding.extend_from_slice(digest::digest(algorithm, &leaf).as_ref());
    Ok(binding)
}

fn invalid_certificate(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}
