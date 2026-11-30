//! Which weights each tier runs, pinned.
//!
//! A tier is a role (see [`crate::tier`]); this is where a role becomes one
//! exact file. Each entry names a Hugging Face repository at a fixed commit,
//! the file in it, its size and its SHA-256. `omnia-modeld fetch` downloads
//! from that commit and refuses anything whose hash differs, and the server
//! refuses to start on a file that no longer matches what was verified.
//!
//! The pins are the point. A model is code that runs on every request, so
//! "the latest Gemma" is no more acceptable here than "the latest" anything
//! else on a machine that acts on its own. Changing a model is changing this
//! file, which puts it in front of a reviewer (see `.github/CODEOWNERS`), and
//! it should come with an `omni eval` run against the new weights.
//!
//! Only the language-model file is pinned. Each repository also carries an
//! `mmproj` file with the image and audio encoders; Omnia plans from text and
//! never loads it.

use crate::tier::Tier;

/// One model file, exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PinnedModel {
    pub tier: Tier,
    /// Hugging Face repository, `owner/name`.
    pub repo: &'static str,
    /// The commit the file is fetched from. A branch name would let the file
    /// change under the pin; a commit cannot.
    pub revision: &'static str,
    pub file: &'static str,
    /// Bytes. Checked before hashing, so a truncated download fails fast.
    pub size: u64,
    /// Lowercase hex SHA-256 of the whole file.
    pub sha256: &'static str,
    pub licence: &'static str,
}

impl PinnedModel {
    /// Where the file is downloaded from.
    pub fn url(&self) -> String {
        format!(
            "https://huggingface.co/{}/resolve/{}/{}",
            self.repo, self.revision, self.file
        )
    }

    /// Size in gigabytes, one decimal, for messages a person reads.
    pub fn size_gb(&self) -> String {
        format!("{:.1} GB", self.size as f64 / 1e9)
    }
}

/// Decision 22: Gemma 4, Apache-2.0 and ungated, so it can be fetched with no
/// account and no token. Google's quantization-aware-trained q4_0 builds hold
/// up better at int4 than quantizing afterwards.
pub const CATALOG: &[PinnedModel] = &[
    PinnedModel {
        tier: Tier::Orchestrator,
        repo: "google/gemma-4-E2B-it-qat-q4_0-gguf",
        revision: "675cff42a74c774d6cb76f76d8eacb49b48c9b93",
        file: "gemma-4-E2B_q4_0-it.gguf",
        size: 3_349_516_256,
        sha256: "fa401b55b07ee70a54c6dae3903c783a6e65064312529ea57175cb5f8dec6634",
        licence: "Apache-2.0",
    },
    PinnedModel {
        tier: Tier::Desktop,
        repo: "google/gemma-4-E4B-it-qat-q4_0-gguf",
        revision: "4b4a2c1d584be7264f87aac328a1bc739ce81b6c",
        file: "gemma-4-E4B_q4_0-it.gguf",
        size: 5_154_941_280,
        sha256: "676c35070db6dbe52f93e9c864ee0fba4eddea94b9c875d9cb10daff453fbaee",
        licence: "Apache-2.0",
    },
];

/// The pinned file for a tier, if the tier runs locally at all.
///
/// `Micro` has no pin (Gemma 4 has nothing that small; open question 1) and
/// `Cloud` never runs here.
pub fn pinned(tier: Tier) -> Option<&'static PinnedModel> {
    CATALOG.iter().find(|model| model.tier == tier)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_pin_is_complete_and_exact() {
        for model in CATALOG {
            assert_eq!(
                model.revision.len(),
                40,
                "{}: revision is a full commit",
                model.file
            );
            assert!(model.revision.bytes().all(|b| b.is_ascii_hexdigit()));
            assert_eq!(
                model.sha256.len(),
                64,
                "{}: sha256 is 64 hex digits",
                model.file
            );
            assert!(model
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
            assert!(model.size > 0);
            assert!(model.file.ends_with(".gguf"));
            // The vision and audio encoders are never what a tier means.
            assert!(!model.file.contains("mmproj"), "{}", model.file);
        }
    }

    #[test]
    fn each_local_tier_has_exactly_one_pin_and_the_rest_have_none() {
        for tier in [Tier::Orchestrator, Tier::Desktop] {
            assert_eq!(CATALOG.iter().filter(|m| m.tier == tier).count(), 1);
        }
        assert_eq!(pinned(Tier::Micro), None);
        assert_eq!(pinned(Tier::Cloud), None);
    }

    #[test]
    fn the_url_names_the_commit_not_a_branch() {
        let model = pinned(Tier::Orchestrator).unwrap();
        assert_eq!(
            model.url(),
            "https://huggingface.co/google/gemma-4-E2B-it-qat-q4_0-gguf/resolve/\
             675cff42a74c774d6cb76f76d8eacb49b48c9b93/gemma-4-E2B_q4_0-it.gguf"
        );
        assert_eq!(model.size_gb(), "3.3 GB");
    }
}
