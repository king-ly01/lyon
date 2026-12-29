#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetUserDefaultGeoName(name: *mut u16, count: i32) -> i32;
    fn GetUserDefaultLocaleName(name: *mut u16, count: i32) -> i32;
}

fn wide(read: unsafe extern "system" fn(*mut u16, i32) -> i32) -> Option<String> {
    let mut buffer = [0u16; 85];
    // SAFETY: the buffer is as long as it is said to be and outlives the call.
    let len =
        usize::try_from(unsafe { read(buffer.as_mut_ptr(), buffer.len() as i32) }).ok()?;
    (len > 1).then(|| String::from_utf16_lossy(&buffer[..len - 1]))
}

pub(crate) fn names() -> (Option<String>, Option<String>) {
    (wide(GetUserDefaultGeoName), wide(GetUserDefaultLocaleName))
}
