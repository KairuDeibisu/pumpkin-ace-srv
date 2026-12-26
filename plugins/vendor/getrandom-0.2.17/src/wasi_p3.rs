//! Entropy from the WASI Preview 3 host.
use crate::Error;
use core::mem::MaybeUninit;

pub fn getrandom_inner(dest: &mut [MaybeUninit<u8>]) -> Result<(), Error> {
    for chunk in dest.chunks_mut(1024) {
        let bytes = wasip3::random::random::get_random_bytes(chunk.len() as u64);
        if bytes.len() != chunk.len() {
            return Err(Error::UNSUPPORTED);
        }
        for (out, byte) in chunk.iter_mut().zip(bytes) {
            out.write(byte);
        }
    }
    Ok(())
}
