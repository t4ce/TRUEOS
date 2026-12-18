//! Shared account label for pixel and terminal Shell3 titles.
use alloc::{format, string::String, vec, vec::Vec};
use trueos_crypto::AccountId;

use super::{MetaFmtStr, OPERATOR, RgbaColor};

#[derive(Default)]
pub(super) struct Identity {
    account: Option<AccountId>,
    username: Option<String>,
    cpu_turbo: bool,
    gpu_turbo: bool,
}

impl Identity {
    pub(super) fn refresh(&mut self, account: Option<AccountId>) -> bool {
        let cpu_turbo =
            crate::power::hwp::profile() == Some(crate::power::hwp_policy::Profile::Performance);
        let gpu_turbo = crate::intel::global_gt_power_mode_marker().active;
        let turbo_changed = self.cpu_turbo != cpu_turbo || self.gpu_turbo != gpu_turbo;
        self.cpu_turbo = cpu_turbo;
        self.gpu_turbo = gpu_turbo;

        if !turbo_changed && self.account == account && (account.is_none() || self.username.is_some())
        {
            return false;
        }
        let username = account.and_then(crate::crypt::account_username);
        let changed = turbo_changed || self.username != username;
        self.account = account;
        self.username = username;
        changed
    }

    pub(super) fn left(&self, time: &str) -> Vec<MetaFmtStr> {
        let mut runs = if self.cpu_turbo || self.gpu_turbo {
            let mut o = MetaFmtStr::new("O");
            if self.cpu_turbo {
                o = o.color(RgbaColor::Pink);
            }
            let mut s = MetaFmtStr::new("S");
            if self.gpu_turbo {
                s = s.color(RgbaColor::Pink);
            }
            vec![
                MetaFmtStr::new("True"),
                o,
                s,
                MetaFmtStr::new(format!(" {OPERATOR} {time}")),
            ]
        } else {
            vec![MetaFmtStr::new(format!("TrueOS {OPERATOR} {time}"))]
        };
        if let Some(username) = &self.username {
            let mut display = username.clone();
            if let Some(first) = display.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            runs.push(MetaFmtStr::new(" "));
            runs.push(MetaFmtStr::new(display).color(RgbaColor::Cyan));
        }
        runs
    }
}
