use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub(super) struct TestDir(PathBuf);

impl TestDir {
    pub(super) fn new(label: &str) -> io::Result<Self> {
        Self::beside(&std::env::temp_dir().join(format!("drover-scrub-{label}-{}", std::process::id())))
    }

    fn beside(wanted: &Path) -> io::Result<Self> {
        let mut dir = wanted.to_path_buf();
        let mut tries = 0_u32;
        while let Err(e) = fs::create_dir(&dir) {
            if e.kind() != io::ErrorKind::AlreadyExists {
                return Err(e);
            }
            tries += 1;
            dir = wanted.with_extension(tries.to_string());
        }
        Ok(Self(dir))
    }
}

impl std::ops::Deref for TestDir {
    type Target = Path;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

#[test]
fn a_test_folder_never_takes_the_place_of_an_existing_one() -> io::Result<()> {
    let outer = TestDir::new("collision")?;
    let taken = outer.join("taken");
    fs::create_dir(&taken)?;
    fs::write(taken.join("file"), "keep")?;
    let (first, second) = (TestDir::beside(&taken)?, TestDir::beside(&taken)?);
    assert_eq!((&first.0, &second.0), (&outer.join("taken.1"), &outer.join("taken.2")));
    assert!(TestDir::beside(&outer.join("no/parent")).is_err());
    drop((first, second));
    assert_eq!(fs::read_dir(&*outer)?.count(), 1);
    assert_eq!(fs::read_to_string(taken.join("file"))?, "keep");
    Ok(())
}
