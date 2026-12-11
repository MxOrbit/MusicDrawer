use std::{
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom},
    os::unix::fs::FileExt,
};

use anyhow::Result;
use lofty::{
    config::{ParseOptions, ParsingMode},
    file::AudioFile,
    mpeg::MpegFile,
};

const ID3V1_BYTES: usize = 128;
const YEAR_OFFSET: usize = 93;
const YEAR_BYTES: usize = 4;

pub(super) fn read_strict(mut reader: BufReader<&File>) -> Result<MpegFile> {
    let options = ParseOptions::new().parsing_mode(ParsingMode::Strict);
    reader.rewind()?;
    let file = *reader.get_ref();
    let Some(footer_offset) = file.metadata()?.len().checked_sub(ID3V1_BYTES as u64) else {
        return Ok(MpegFile::read_from(&mut reader, options)?);
    };
    let mut footer = [0; ID3V1_BYTES];
    file.read_exact_at(&mut footer, footer_offset)?;
    if !footer.starts_with(b"TAG")
        || footer[YEAR_OFFSET..YEAR_OFFSET + YEAR_BYTES]
            .iter()
            .all(u8::is_ascii_digit)
    {
        return Ok(MpegFile::read_from(&mut reader, options)?);
    }

    // Lofty 0.24 rejects even an empty ID3v1 year in strict mode. Supply
    // four digits to that parser and discard the synthetic year immediately.
    // The underlying file remains untouched, including its legacy footer.
    let mut input = YearMasked {
        reader,
        position: 0,
        year: footer_offset + YEAR_OFFSET as u64,
    };
    let mut parsed = MpegFile::read_from(&mut input, options)?;
    if let Some(tag) = parsed.id3v1_mut() {
        tag.year = None;
    }
    Ok(parsed)
}

struct YearMasked<R> {
    reader: R,
    position: u64,
    year: u64,
}

impl<R: Read> Read for YearMasked<R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let read = self.reader.read(bytes)?;
        let end = self.position + read as u64;
        let start_overlap = self.position.max(self.year);
        let end_overlap = end.min(self.year + YEAR_BYTES as u64);
        if start_overlap < end_overlap {
            let from = (start_overlap - self.position) as usize;
            let to = (end_overlap - self.position) as usize;
            bytes[from..to].fill(b'0');
        }
        self.position = end;
        Ok(read)
    }
}

impl<R: Seek> Seek for YearMasked<R> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.position = self.reader.seek(position)?;
        Ok(self.position)
    }
}
