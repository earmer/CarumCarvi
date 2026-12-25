// Apple’s pasteboard and drag archives use the same length-prefixed items.

fn number(input: &mut &[u8]) -> Option<usize> {
    let (value, rest) = input.split_first_chunk::<4>()?;
    *input = rest;
    Some(u32::from_be_bytes(*value) as usize)
}

pub(super) fn count(input: &mut &[u8]) -> Option<usize> {
    number(input).filter(|&count| count <= 4096)
}

fn bytes<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
    let length = number(input)?;
    let (value, rest) = input.split_at_checked(length)?;
    *input = rest;
    Some(value)
}

pub(super) fn flavor<'a>(
    input: &mut &'a [u8],
    mut alias: impl FnMut(&'a [u8]),
) -> Option<(&'a [u8], &'a [u8])> {
    let kind = bytes(input)?;
    number(input)?; // Flavor flags.
    for _ in 0..count(input)? {
        bytes(input)?; // Alias namespace.
        alias(bytes(input)?);
    }
    Some((kind, bytes(input)?))
}

pub(super) fn append_bytes(buffer: &mut Vec<u8>, bytes: &[u8]) {
    buffer.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    buffer.extend_from_slice(bytes);
}
