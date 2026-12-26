//! Plain text out of a terminal, through one reused libghostty formatter.

use core::ptr::{self, NonNull};

use plx_bug::contract;
use plx_ghostty_sys as sys;

use crate::error::{Error, adopt, check, check_contract};

/// A plain-text formatter bound to one emulator's terminal, which it must
/// not outlive in use. Freeing it touches only its own memory, so it may be
/// dropped after the terminal.
pub(crate) struct TextFormatter(NonNull<sys::GhosttyFormatterImpl>);

/// Whether formatted lines lose their trailing blanks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Trim {
    /// As Ghostty copies a selection to the clipboard.
    Blanks,
    /// Exactly the cells, for comparing a match with its needle.
    Nothing,
}

impl TextFormatter {
    /// A formatter for `terminal` that emits plain text with soft wraps
    /// joined.
    ///
    /// # Errors
    ///
    /// When libghostty-vt cannot create the formatter.
    pub(crate) fn new(terminal: sys::GhosttyTerminal) -> Result<Self, Error> {
        const CALL: &str = "ghostty_formatter_terminal_new";
        let mut raw: sys::GhosttyFormatter = ptr::null_mut();
        // SAFETY: valid out-pointer and allocator; `terminal` is live.
        check(CALL, unsafe {
            sys::ghostty_formatter_terminal_new(crate::alloc::rust(), &raw mut raw, terminal)
        })?;
        let formatter = Self(adopt(raw, CALL));
        let unwrap = true;
        // SAFETY: the formatter is live; `UNWRAP` takes a `bool`.
        unsafe {
            formatter.set(
                "ghostty_formatter_set(UNWRAP)",
                sys::GhosttyFormatterOption::GHOSTTY_FORMATTER_OPT_UNWRAP,
                (&raw const unwrap).cast(),
            );
        }
        Ok(formatter)
    }

    /// Appends the plain text of `selection` to `out`.
    ///
    /// `selection` must have just been derived from the terminal's active
    /// screen, with no mutating terminal call since.
    pub(crate) fn append(&self, selection: &sys::GhosttySelection, trim: Trim, out: &mut Vec<u8>) {
        let trim = trim == Trim::Blanks;
        // SAFETY: the formatter is live; `TRIM` takes a `bool` and
        // `SELECTION` a `GhosttySelection`, which the formatter copies. The
        // selection's references are fresh, as the caller guarantees.
        unsafe {
            self.set(
                "ghostty_formatter_set(TRIM)",
                sys::GhosttyFormatterOption::GHOSTTY_FORMATTER_OPT_TRIM,
                (&raw const trim).cast(),
            );
            self.set(
                "ghostty_formatter_set(SELECTION)",
                sys::GhosttyFormatterOption::GHOSTTY_FORMATTER_OPT_SELECTION,
                ptr::from_ref(selection).cast(),
            );
        }
        let formatter = self.0.as_ptr();
        if out.capacity() == out.len() {
            // No room to try: one pass into a buffer of the library's own
            // sizing beats a pass that only measures and a second that
            // writes (whole-pane text would be formatted twice).
            self.append_allocated(out);
            return;
        }
        loop {
            let len = out.len();
            let spare = out.capacity() - len;
            let mut written = 0_usize;
            // SAFETY: the formatter and its terminal are live; the buffer is
            // the vector's spare capacity, `spare` bytes from its end.
            let result = unsafe {
                sys::ghostty_formatter_format_buf(
                    formatter,
                    out.as_mut_ptr().add(len),
                    spare,
                    &raw mut written,
                )
            };
            if result == sys::GhosttyResult::GHOSTTY_OUT_OF_SPACE {
                // `written` is the size the whole text needs.
                out.reserve(written);
                continue;
            }
            check_contract("ghostty_formatter_format_buf", result);
            contract!(
                written <= spare,
                "formatted text fits the buffer it was written to"
            );
            // SAFETY: the call initialised `written` bytes after `len`,
            // within capacity.
            unsafe { out.set_len(len + written) };
            return;
        }
    }

    /// Appends the formatter's text to `out` through a buffer the library
    /// sizes and allocates with plx's allocator.
    fn append_allocated(&self, out: &mut Vec<u8>) {
        let mut bytes: *mut u8 = ptr::null_mut();
        let mut len = 0_usize;
        // SAFETY: the formatter and its terminal are live; the out-pointers
        // are valid; the buffer is allocated with plx's allocator and freed
        // with it below.
        let result = unsafe {
            sys::ghostty_formatter_format_alloc(
                self.0.as_ptr(),
                crate::alloc::rust(),
                &raw mut bytes,
                &raw mut len,
            )
        };
        check_contract("ghostty_formatter_format_alloc", result);
        if bytes.is_null() {
            // Empty text: nothing was allocated.
            return;
        }
        // SAFETY: on success `bytes` holds `len` initialised bytes, owned by
        // us until freed.
        out.extend_from_slice(unsafe { core::slice::from_raw_parts(bytes, len) });
        // SAFETY: allocated by the call above with this allocator and length.
        unsafe { sys::ghostty_free(crate::alloc::rust(), bytes, len) };
    }

    /// Sets formatter option `option` to `value`.
    ///
    /// # Safety
    ///
    /// `value` points to the type `option` documents.
    unsafe fn set(
        &self,
        call: &'static str,
        option: sys::GhosttyFormatterOption,
        value: *const core::ffi::c_void,
    ) {
        // SAFETY: the formatter is live; the caller's contract.
        check_contract(call, unsafe {
            sys::ghostty_formatter_set(self.0.as_ptr(), option, value)
        });
    }
}

impl Drop for TextFormatter {
    fn drop(&mut self) {
        // SAFETY: this handle owns the formatter and frees it exactly once.
        unsafe { sys::ghostty_formatter_free(self.0.as_ptr()) };
    }
}
