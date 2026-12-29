use crate::{
    Target,
    profiles::{Profile, SavedProfile},
};
use std::io;
#[derive(Clone)]
pub struct TemporaryOrigin {
    profile: Profile,
    target: Target,
}
impl TemporaryOrigin {
    pub fn new(profile: Profile) -> io::Result<Self> {
        let target = profile.target()?;
        Ok(Self { profile, target })
    }
    pub fn profile(&self) -> &Profile {
        &self.profile
    }
    pub fn target(&self) -> Target {
        self.target.clone()
    }
    pub fn promoted(&self, label: &str) -> io::Result<Profile> {
        let mut p = self.profile.clone();
        p.label = label.trim().to_owned();
        p.validate()?;
        Ok(p)
    }
    pub fn accepts(&self, saved: &SavedProfile) -> bool {
        self.promoted(&saved.profile.label).ok().as_ref() == Some(&saved.profile)
    }
}
