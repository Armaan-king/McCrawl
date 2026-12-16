//! The URL file: what is written comes back, at once or in another process, and nothing that
//! doesn't belong to a save survives it.

use mccrawl::frontier::UrlEntry;
use mccrawl::journal::{Journal, Place};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use url::Url;

fn path(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("mccrawl-journal-{name}-{}", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

fn entry(n: usize) -> UrlEntry {
    UrlEntry {
        url: Url::parse(&format!("https://h{}.com/{n}", n % 7)).unwrap(),
        depth: n as u16,
        priority: -(n as i32),
        parent: (n % 2 == 1).then(|| Arc::from(format!("https://p.com/\"{n}\"\\"))),
        retries: (n % 3) as u8,
        redirect_hops: (n % 5) as u8,
    }
}

type Lines = (Vec<(Place, UrlEntry)>, Vec<u64>);

/// Resumes the file and returns it with everything it passed on.
fn resume(path: &Path, len: u64) -> std::io::Result<(Journal, Lines)> {
    let (mut queued, mut done) = (Vec::new(), Vec::new());
    let j = Journal::resume(path, len, |p, e| queued.push((p, e)), |at| done.push(at))?;
    Ok((j, (queued, done)))
}

#[test]
fn every_entry_comes_back_whether_or_not_it_is_on_disk_yet() {
    let p = path("back");
    let mut j = Journal::create(&p).unwrap();
    // About 1 MB, so the 64 KB buffer is written out many times along the way.
    let mut places = Vec::new();
    for n in 0..10_000 {
        places.push(j.queued(&entry(n)));
        // The one just queued is still in memory, unless this was the write.
        assert_eq!(j.read(places[n]), Some(entry(n)));
        // And an old one isn't. Reading must not move where the next write goes.
        assert_eq!(j.read(places[n / 2]), Some(entry(n / 2)));
    }
    assert!(places.windows(2).all(|w| w[0].at < w[1].at));
    j.check().unwrap();
    let (len, _) = j.save().unwrap();
    assert_eq!(std::fs::metadata(&p).unwrap().len(), len);
    for (n, &place) in places.iter().enumerate() {
        assert_eq!(j.read(place), Some(entry(n)));
    }
    std::fs::remove_file(&p).unwrap();
}

#[test]
fn a_resumed_file_holds_what_was_there_at_the_save_and_goes_on_from_it() {
    let p = path("resume");
    let mut j = Journal::create(&p).unwrap();
    let a: Vec<Place> = (0..3).map(|n| j.queued(&entry(n))).collect();
    j.done(a[1].at);
    let (len, _) = j.save().unwrap();
    // After the save: these don't count.
    j.done(a[0].at);
    for n in 100..5000 {
        j.queued(&entry(n));
    }
    drop(j);
    assert!(std::fs::metadata(&p).unwrap().len() > len);

    let (mut j, (queued, done)) = resume(&p, len).unwrap();
    let want: Vec<_> = (0..3).map(|n| (a[n], entry(n))).collect();
    assert_eq!((queued, done), (want, vec![a[1].at]));
    assert_eq!(std::fs::metadata(&p).unwrap().len(), len);
    let next = j.queued(&entry(7));
    assert_eq!(next.at, len);
    assert_eq!(
        (j.read(next), j.read(a[2])),
        (Some(entry(7)), Some(entry(2)))
    );
    j.done(a[2].at);
    let (longer, _) = j.save().unwrap();
    assert_eq!(j.read(next), Some(entry(7)));
    drop(j);
    let (_, (queued, done)) = resume(&p, longer).unwrap();
    assert_eq!((queued.len(), done), (4, vec![a[1].at, a[2].at]));
    // Nothing saved yet is fine too.
    let (_, (queued, done)) = resume(&p, 0).unwrap();
    assert_eq!((queued.len(), done.len()), (0, 0));
    std::fs::remove_file(&p).unwrap();
}

#[test]
fn a_file_that_doesnt_fit_the_save_is_refused_and_left_alone() {
    let p = path("broken");
    let mut j = Journal::create(&p).unwrap();
    let place = j.queued(&entry(1));
    j.done(place.at);
    let (len, _) = j.save().unwrap();
    drop(j);
    let good = std::fs::read(&p).unwrap();
    let junk = |at: usize, byte: u8| {
        let mut bytes = good.clone();
        bytes[at] = byte;
        bytes
    };
    let cases = [
        (good[..good.len() - 1].to_vec(), len, "cut off"), // shorter than the save
        (good.clone(), len - 1, "cut off"),                // a save in the middle of a line
        (good.clone(), len + 1, "cut off"),
        (junk(5, b'\n'), len, "at byte 0"),
        (
            junk(good.len() - 2, b'x'),
            len,
            &format!("at byte {}", place.len + 1),
        ),
        (junk(0, 0xFF), len, "at byte 0"),
    ];
    for (bytes, len, why) in cases {
        std::fs::write(&p, &bytes).unwrap();
        let e = resume(&p, len).err().expect(why);
        assert_eq!(e.kind(), ErrorKind::InvalidData, "{e}");
        let (e, name) = (e.to_string(), p.to_str().unwrap());
        assert!(e.contains(why) && e.contains(name), "{e}");
        assert_eq!(std::fs::read(&p).unwrap(), bytes);
    }
    std::fs::remove_file(&p).unwrap();
    assert_eq!(resume(&p, 0).err().unwrap().kind(), ErrorKind::NotFound);
}

#[test]
fn one_crawl_at_a_time() {
    let p = path("lock");
    let mut j = Journal::create(&p).unwrap();
    j.queued(&entry(1));
    let (len, _) = j.save().unwrap();
    assert_eq!(
        Journal::create(&p).err().unwrap().kind(),
        ErrorKind::AlreadyExists
    );
    let e = resume(&p, 0).err().unwrap();
    assert_eq!(e.kind(), ErrorKind::ResourceBusy);
    assert!(e.to_string().contains("in use by another crawl"), "{e}");
    assert_eq!(
        std::fs::metadata(&p).unwrap().len(),
        len,
        "cut while in use"
    );
    drop(j);
    resume(&p, len).unwrap();
    std::fs::remove_file(&p).unwrap();
}

/// A disk that is full, as a limit on the size of the files this process writes. It is far
/// above what the other tests write.
#[cfg(unix)]
#[test]
fn an_error_is_kept_and_nothing_goes_on_after_it() {
    // A failed write.
    let p = path("full");
    let mut j = Journal::create(&p).unwrap();
    let limit = libc::rlimit {
        rlim_cur: 8 << 20,
        rlim_max: libc::RLIM_INFINITY,
    };
    // SAFETY: plain calls; with the signal ignored, a write over the limit is an error.
    unsafe {
        libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
    }
    let first = j.queued(&entry(0));
    for n in 1..100_000 {
        j.queued(&entry(n));
    }
    let e = j.check().unwrap_err();
    assert_eq!(e.kind(), ErrorKind::FileTooLarge);
    assert!(e.to_string().contains(p.to_str().unwrap()), "{e}");
    assert!(j.check().is_err(), "forgotten once asked for");
    assert_eq!(j.read(first), None);
    assert!(j.save().is_err(), "saved a file with a hole in it");
    std::fs::remove_file(&p).unwrap();

    // A failed read: the file was cut behind its back.
    let p = path("cut");
    let mut j = Journal::create(&p).unwrap();
    let place = j.queued(&entry(0));
    let (len, _) = j.save().unwrap();
    let cut = std::fs::File::options().write(true).open(&p).unwrap();
    cut.set_len(3).unwrap();
    assert_eq!(j.read(place), None);
    assert_eq!(j.check().unwrap_err().kind(), ErrorKind::UnexpectedEof);
    cut.set_len(len).unwrap();
    assert_eq!(j.read(place), None);
    j.queued(&entry(1));
    assert!(j.save().is_err());
    assert_eq!(
        std::fs::metadata(&p).unwrap().len(),
        len,
        "written after an error"
    );
    std::fs::remove_file(&p).unwrap();
}
