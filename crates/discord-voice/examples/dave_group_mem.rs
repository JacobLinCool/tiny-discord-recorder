//! Memory simulation of an **N-member DAVE MLS group** — the part of a live+DAVE
//! recorder's footprint that scales with the number of simultaneous speakers.
//!
//! DAVE keeps one MLS ratchet-tree member + one `davey` decryptor per speaker.
//! The ratchet tree (P-256 public keys, ~2N nodes) is by far the dominant
//! scaling cost; each `davey::Decryptor` is ~1 KB on top. This bench builds a
//! real openmls 0.8 group (the exact DAVE ciphersuite) with N members and holds
//! it, so its resident memory can be measured.
//!
//! Run (peak RSS via the OS):
//!   /usr/bin/time -l ./target/release/examples/dave_group_mem 64        # macOS
//!   for n in 8 32 64; do /usr/bin/time -l .../dave_group_mem $n; done
//! On Linux it also self-reports VmHWM, and it can run inside the
//! `scripts/bench-linux-live.sh` cgroup for `memory.peak`.

use openmls::prelude::*;
use openmls_basic_credential::SignatureKeyPair;
use openmls_rust_crypto::OpenMlsRustCrypto;

/// DAVE v1 = MLS ciphersuite 2.
const DAVE_CS: Ciphersuite = Ciphersuite::MLS_128_DHKEMP256_AES128GCM_SHA256_P256;

fn member(id: u64, provider: &impl OpenMlsProvider) -> (CredentialWithKey, SignatureKeyPair) {
    // DAVE identifies members by the big-endian u64 user id (basic credential).
    let credential = BasicCredential::new(id.to_be_bytes().to_vec());
    let signer = SignatureKeyPair::new(DAVE_CS.signature_algorithm()).expect("signature key pair");
    signer.store(provider.storage()).expect("store signer");
    (
        CredentialWithKey {
            credential: credential.into(),
            signature_key: signer.public().into(),
        },
        signer,
    )
}

fn main() {
    let n: usize = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(64);
    assert!(n >= 1, "N must be >= 1");

    // The "recorder" member that holds the group (what a live recorder keeps).
    let provider = OpenMlsRustCrypto::default();
    let (recorder_cwk, recorder_signer) = member(1, &provider);
    let cfg = MlsGroupCreateConfig::builder()
        .ciphersuite(DAVE_CS)
        .use_ratchet_tree_extension(true)
        .build();
    let group_id = GroupId::from_slice(&1u64.to_be_bytes());
    let mut group =
        MlsGroup::new_with_group_id(&provider, &recorder_signer, &cfg, group_id, recorder_cwk)
            .expect("create group");

    // Build N-1 other members' key packages, each in a throwaway provider that is
    // dropped immediately — so only the recorder's group state remains resident.
    let mut key_packages = Vec::with_capacity(n - 1);
    for id in 2..=n as u64 {
        let p = OpenMlsRustCrypto::default();
        let (cwk, signer) = member(id, &p);
        let kpb = KeyPackage::builder()
            .build(DAVE_CS, &p, &signer, cwk)
            .expect("key package");
        key_packages.push(kpb.key_package().clone());
        // `p` and `signer` (the member's private state) drop here.
    }

    if !key_packages.is_empty() {
        group
            .add_members(&provider, &recorder_signer, &key_packages)
            .expect("add members");
        group.merge_pending_commit(&provider).expect("merge commit");
    }
    drop(key_packages);

    let members = group.members().count();
    println!("DAVE MLS group built: {members} members (P-256 ratchet tree, ratchet-tree ext)");

    // Self-reported peak RSS on Linux (VmHWM); on macOS use `/usr/bin/time -l`.
    let mem = recorder_core::mem::process_memory();
    match mem.peak_rss_bytes {
        Some(b) => println!(
            "self peak RSS: {b} bytes ({:.2} MiB) [{}]",
            b as f64 / 1048576.0,
            mem.source
        ),
        None => {
            println!("self peak RSS: unavailable on this OS — use `/usr/bin/time -l` or the cgroup")
        }
    }

    // Hold the group resident so an external sampler (vmmap) can read the
    // steady-state footprint. HOLD_MS controls how long.
    let hold_ms: u64 = std::env::var("HOLD_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    println!(
        "holding group resident for {hold_ms} ms (pid {})",
        std::process::id()
    );
    std::thread::sleep(std::time::Duration::from_millis(hold_ms));
    // Touch the group so the optimiser cannot drop it early.
    std::hint::black_box(&group);
    println!("done (members held: {})", group.members().count());
}
