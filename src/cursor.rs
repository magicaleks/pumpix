use std::io;

/// Little-endian reader that fails instead of reading past the end.
pub struct Cursor<'a>(pub &'a [u8]);

impl Cursor<'_> {
    pub fn skip(&mut self, n: usize) -> io::Result<()> {
        self.0 = self.0.get(n..).ok_or(io::ErrorKind::UnexpectedEof)?;
        Ok(())
    }

    pub fn take<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let (head, rest) = self.0.split_first_chunk().ok_or(io::ErrorKind::UnexpectedEof)?;
        self.0 = rest;
        Ok(*head)
    }

    pub fn flag(&mut self) -> io::Result<bool> {
        Ok(self.take::<1>()? != [0])
    }

    pub fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.take()?))
    }

    pub fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.take()?))
    }

    pub fn f64(&mut self) -> io::Result<f64> {
        Ok(f64::from_le_bytes(self.take()?))
    }

    pub fn skip_string(&mut self) -> io::Result<()> {
        let len = self.u32()?;
        self.skip(len as usize)
    }
}
