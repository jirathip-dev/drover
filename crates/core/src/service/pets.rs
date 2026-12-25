use super::DroverService;
use crate::pets::{agent_name, Pet, PetError, PetList, PetSheet, PetSource};

impl DroverService {
    /// Every pet that can be shown, and the installed pet each agent uses.
    pub fn pets(&self) -> Result<PetList, PetError> {
        Ok(self
            .pets
            .list(self.with_read_store(super::super::db::Store::pet_choices)?))
    }

    pub fn pet_sheet(&self, id: &str) -> Result<PetSheet, PetError> {
        self.pets.sheet(id)
    }

    pub fn choose_pet(&self, agent: &str, pet: &str) -> Result<PetList, PetError> {
        let agent = agent_name(agent)?;
        let _changing = self.pets.lock();
        self.pets.has(pet)?;
        self.with_store(|s| s.choose_pet(&agent, pet))?;
        self.pets()
    }

    /// Check an untrusted pet file and keep Drover's own copy. A link is downloaded, so this can take 30 seconds.
    pub fn add_pet(&self, source: PetSource) -> Result<Pet, PetError> {
        self.pets.add(source)
    }

    pub fn remove_pet(&self, id: &str) -> Result<PetList, PetError> {
        let _changing = self.pets.lock();
        self.pets.remove(id, || self.with_store(|s| s.forget_pet(id)))?;
        self.pets()
    }
}

#[cfg(test)]
impl DroverService {
    pub(crate) fn with_pet_downloads(mut self, fetch: crate::pets::Fetch) -> Self {
        self.pets.fetch_with(fetch);
        self
    }
}
