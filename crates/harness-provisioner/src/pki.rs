//! Platform CA for the sandbox control channel.
//!
//! * The CA certificate (public) is baked into the LXC template.
//! * The CA key stays on the Burrow VM; it signs the control endpoint's server
//!   certificate and each sandbox's client certificate at enrollment.
//! * Sandbox keys are generated inside the sandbox; only CSRs travel.

use std::net::IpAddr;

use anyhow::{Context, Result, anyhow, bail};
use harness_sandbox_proto as proto;
use rcgen::{
    BasicConstraints, CertificateParams, CertificateSigningRequestParams, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose, SanType, SerialNumber,
};
use time::{Duration, OffsetDateTime};

pub struct Pem {
    pub cert_pem: String,
    pub key_pem: String,
}

fn serial() -> SerialNumber {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 16];
    ring::rand::SystemRandom::new().fill(&mut b).expect("system RNG");
    b[0] &= 0x7f; // positive
    SerialNumber::from_slice(&b)
}

fn validity(p: &mut CertificateParams, days: i64) {
    let now = OffsetDateTime::now_utc();
    p.not_before = now - Duration::hours(1);
    p.not_after = now + Duration::days(days);
}

fn dn(cn: &str) -> DistinguishedName {
    let mut d = DistinguishedName::new();
    d.push(DnType::OrganizationName, "Burrow sandboxes");
    d.push(DnType::CommonName, cn);
    d
}

/// New self-signed CA (10 years, path length 0).
pub fn generate_ca(cn: &str) -> Result<Pem> {
    let key = KeyPair::generate()?;
    let mut p = CertificateParams::new(Vec::<String>::new())?;
    p.distinguished_name = dn(cn);
    p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign, KeyUsagePurpose::DigitalSignature];
    p.serial_number = Some(serial());
    validity(&mut p, 3650);
    let cert = p.self_signed(&key)?;
    Ok(Pem { cert_pem: cert.pem(), key_pem: key.serialize_pem() })
}

pub struct Issuer {
    cert: rcgen::Certificate,
    key: KeyPair,
    pub ca_pem: String,
}

impl Issuer {
    pub fn from_pem(ca_cert_pem: &str, ca_key_pem: &str) -> Result<Self> {
        let key = KeyPair::from_pem(ca_key_pem).context("CA key")?;
        let params = CertificateParams::from_ca_cert_pem(ca_cert_pem).context("CA certificate")?;
        // Re-creating the issuer object: same subject and key, which is all
        // that signing needs.
        let cert = params.self_signed(&key)?;
        Ok(Issuer { cert, key, ca_pem: ca_cert_pem.to_string() })
    }

    /// Server certificate for the control endpoint (IP and/or DNS SANs).
    pub fn issue_server(&self, ips: &[IpAddr], dns: &[String], days: i64) -> Result<Pem> {
        let key = KeyPair::generate()?;
        let mut p = CertificateParams::new(dns.to_vec())?;
        for ip in ips {
            p.subject_alt_names.push(SanType::IpAddress(*ip));
        }
        let cn = ips.first().map(|i| i.to_string()).or_else(|| dns.first().cloned()).unwrap_or_default();
        p.distinguished_name = dn(&format!("harness-control {cn}"));
        p.is_ca = IsCa::ExplicitNoCa;
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        p.serial_number = Some(serial());
        validity(&mut p, days);
        let cert = p.signed_by(&key, &self.cert, &self.key)?;
        Ok(Pem { cert_pem: cert.pem(), key_pem: key.serialize_pem() })
    }

    /// Sign a sandbox CSR. Nothing from the CSR but its public key is used:
    /// subject, SANs, usages and validity are set here.
    pub fn sign_client_csr(&self, csr_pem: &str, vmid: u32, days: i64) -> Result<String> {
        let mut csr = CertificateSigningRequestParams::from_pem(csr_pem).map_err(|e| anyhow!("bad CSR: {e}"))?;
        let mut p = CertificateParams::new(Vec::<String>::new())?;
        p.distinguished_name = dn(&proto::client_cert_cn(vmid));
        p.is_ca = IsCa::ExplicitNoCa;
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        p.serial_number = Some(serial());
        validity(&mut p, days);
        csr.params = p;
        Ok(csr.signed_by(&self.cert, &self.key)?.pem())
    }
}

/// Common name of a DER certificate.
pub fn cert_common_name(der: &[u8]) -> Result<String> {
    let (_, cert) = x509_parser::parse_x509_certificate(der).map_err(|e| anyhow!("parse certificate: {e}"))?;
    let cn = cert
        .subject()
        .iter_common_name()
        .next()
        .ok_or_else(|| anyhow!("certificate has no CN"))?
        .as_str()
        .map_err(|e| anyhow!("CN not a string: {e}"))?
        .to_string();
    Ok(cn)
}

/// VMID bound into a sandbox client certificate.
pub fn client_cert_vmid(der: &[u8]) -> Result<u32> {
    let cn = cert_common_name(der)?;
    match proto::parse_client_cert_cn(&cn) {
        Some(v) => Ok(v),
        None => bail!("certificate CN {cn:?} is not a sandbox identity"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::CertificateDer;
    use rustls::pki_types::pem::PemObject;

    fn der(pem: &str) -> Vec<u8> {
        CertificateDer::from_pem_slice(pem.as_bytes()).unwrap().to_vec()
    }

    #[test]
    fn ca_server_and_client() {
        let ca = generate_ca("test CA").unwrap();
        let issuer = Issuer::from_pem(&ca.cert_pem, &ca.key_pem).unwrap();
        let srv = issuer.issue_server(&["10.88.0.1".parse().unwrap()], &[], 30).unwrap();
        assert!(cert_common_name(&der(&srv.cert_pem)).unwrap().contains("10.88.0.1"));

        // Sandbox side: CSR with a hostile subject; the issued cert ignores it.
        let key = KeyPair::generate().unwrap();
        let mut p = CertificateParams::new(vec!["evil.example".to_string()]).unwrap();
        p.distinguished_name.push(DnType::CommonName, "sandbox-1");
        let csr = p.serialize_request(&key).unwrap().pem().unwrap();
        let cert = issuer.sign_client_csr(&csr, 2001, 30).unwrap();
        assert_eq!(client_cert_vmid(&der(&cert)).unwrap(), 2001);
        let cert_der = der(&cert);
        let (_, parsed) = x509_parser::parse_x509_certificate(&cert_der).unwrap();
        assert!(parsed.subject_alternative_name().unwrap().is_none());
        // Public key is the sandbox's.
        assert_eq!(parsed.public_key().subject_public_key.data.as_ref(), key.public_key_raw());
    }

    #[test]
    fn rejects_garbage_csr() {
        let ca = generate_ca("t").unwrap();
        let issuer = Issuer::from_pem(&ca.cert_pem, &ca.key_pem).unwrap();
        assert!(issuer.sign_client_csr("not a csr", 1, 1).is_err());
    }
}
