//! Small, bounded control/IPC envelopes. These never transport compressed video over QUIC.
use platform::video::{Color, Layout, Matrix, Picture};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
pub(super) const MAGIC: &[u8; 5] = b"SGS\x01\x00";
pub(super) const MAX_CONTROL: usize = 16 * 1024;
pub(super) const MAX_PICTURE: usize = 3840 * 2160 * 3 / 2 + 16;
pub(super) const MAX_AUDIO: usize = 5760 * 2 * 4;

pub(super) async fn read_blob<R: AsyncRead + Unpin>(
	reader: &mut R,
	max: usize,
) -> Result<Vec<u8>, String> {
	let length = reader
		.read_u32()
		.await
		.map_err(|_| "Streaming connection closed")? as usize;
	if length > max {
		return Err("Streaming payload exceeds its limit".into());
	}
	let mut data = vec![0; length];
	reader
		.read_exact(&mut data)
		.await
		.map_err(|_| "Truncated streaming payload")?;
	Ok(data)
}
pub(super) async fn write_blob<W: AsyncWrite + Unpin>(
	writer: &mut W,
	data: &[u8],
) -> Result<(), String> {
	if data.len() > MAX_CONTROL {
		return Err("Streaming control message exceeds its limit".into());
	}
	writer
		.write_u32(data.len() as u32)
		.await
		.map_err(|_| "Streaming connection closed")?;
	writer
		.write_all(data)
		.await
		.map_err(|_| "Streaming connection closed".into())
}
pub(super) fn picture(data: &[u8]) -> Result<(Picture<&[u8]>, bool), String> {
	if data.len() < 16 {
		return Err("Truncated Moonlight picture header".into());
	}
	let width = u32::from_be_bytes(data[0..4].try_into().unwrap());
	let height = u32::from_be_bytes(data[4..8].try_into().unwrap());
	if width == 0
		|| height == 0
		|| width > 3840
		|| height > 2160
		|| data[9] > 3
		|| data[10] > 1
		|| data[11] != 0
	{
		return Err("Invalid Moonlight picture metadata".into());
	}
	let layout = match data[8] {
		1 => Layout::Nv12,
		2 => Layout::I420,
		_ => return Err("Unsupported Moonlight picture layout".into()),
	};
	let picture = Picture {
		width,
		height,
		layout,
		color: Color {
			matrix: if data[9] & 2 != 0 {
				Matrix::Bt709
			} else {
				Matrix::Bt601
			},
			full_range: data[9] & 1 != 0,
		},
		rotation: 0,
		data: &data[16..],
	};
	if !picture.is_valid() {
		return Err("Moonlight picture planes do not match its dimensions".into());
	}
	Ok((picture, data[10] != 0))
}
#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn rejects_oversized_and_truncated_helper_pictures() {
		let mut frame = vec![0; 16 + 6];
		frame[3] = 2;
		frame[7] = 2;
		frame[8] = 2;
		assert!(picture(&frame).is_ok());
		assert!(picture(&frame[..21]).is_err());
		frame[..4].copy_from_slice(&u32::MAX.to_be_bytes());
		assert!(picture(&frame).is_err());
	}
	#[tokio::test]
	async fn rejects_control_length_before_allocating_payload() {
		let bytes = (MAX_CONTROL as u32 + 1).to_be_bytes();
		assert!(read_blob(&mut &bytes[..], MAX_CONTROL).await.is_err());
	}
}
