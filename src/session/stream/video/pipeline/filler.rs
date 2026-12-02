fn start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
	let mut i = from;
	while i + 3 <= data.len() {
		if data[i..].starts_with(&[0, 0, 0, 1]) {
			return Some((i, i + 4));
		}
		if data[i..].starts_with(&[0, 0, 1]) {
			return Some((i, i + 3));
		}
		i += 1;
	}
	None
}

pub(super) fn remove_hevc_filler(data: &mut Vec<u8>) -> usize {
	let Some((first, _)) = start_code(data, 0) else {
		return 0;
	};
	let mut read = first;
	let mut write = first;
	while let Some((start, header)) = start_code(data, read) {
		let end = start_code(data, header).map_or(data.len(), |(offset, _)| offset);
		let filler = header + 2 <= end && (data[header] >> 1) & 63 == 38;
		if !filler {
			data.copy_within(start..end, write);
			write += end - start;
		}
		read = end;
	}
	let removed = data.len() - write;
	data.truncate(write);
	removed
}

#[cfg(test)]
mod tests {
	use super::remove_hevc_filler;
	#[test]
	fn preserves_headers_slices_and_escaped_payload() {
		let mut data = vec![
			0, 0, 0, 1, 64, 1, 9, 0, 0, 1, 2, 1, 0, 0, 3, 1, 9, 0, 0, 0, 1, 76, 1, 255, 128, 0, 0, 1, 2, 1, 8,
		];
		let expected = vec![0, 0, 0, 1, 64, 1, 9, 0, 0, 1, 2, 1, 0, 0, 3, 1, 9, 0, 0, 1, 2, 1, 8];
		assert_eq!(remove_hevc_filler(&mut data), 8);
		assert_eq!(data, expected);
	}
	#[test]
	fn preserves_non_annex_b_and_short_headers() {
		for original in [vec![], vec![1, 2, 3], vec![0, 0, 1], vec![0, 0, 1, 76]] {
			let mut data = original.clone();
			assert_eq!(remove_hevc_filler(&mut data), 0);
			assert_eq!(data, original);
		}
	}
	#[test]
	fn preserves_avc_type_12_and_hdr_sei() {
		let original = vec![
			0, 0, 1, 12, 255, 128, 0, 0, 1, 78, 1, 137, 1, 9, 128, 0, 0, 1, 80, 1, 144, 1, 8, 128,
		];
		let mut data = original.clone();
		assert_eq!(remove_hevc_filler(&mut data), 0);
		assert_eq!(data, original);
	}
	#[test]
	fn retains_leading_zeroes_and_removes_consecutive_filler() {
		let mut data = vec![0, 0, 0, 0, 1, 76, 1, 128, 0, 0, 1, 76, 1, 128, 0, 0, 1, 2, 1, 9];
		remove_hevc_filler(&mut data);
		assert_eq!(data, vec![0, 0, 0, 1, 2, 1, 9]);
	}
}
