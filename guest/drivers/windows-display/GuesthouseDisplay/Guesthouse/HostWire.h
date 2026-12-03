#pragma once

// The frame wire as this driver speaks it to a Windows host's viewer over a Hyper-V socket: the
// packets of guesthouse-frames-core's wire.rs and message.rs (Rust, shared by every host) that a
// Windows guest needs. The bytes are pinned on both sides: wire/tests.rs in the Rust crate
// (slots_wanted_is_the_bytes_the_driver_writes, a_frame_and_a_release_are_the_bytes_...) and
// tests/host_wire_test.cpp here. Change one, change both.
//
// A Windows guest can't share its buffers with the host, so it asks the host for a ring
// (SlotsWanted, with this process's ID); the host makes the slots, puts them in this process and
// sends their handles (Handles). Each frame goes in a free slot under the slot's keyed mutex (key 0
// to write, key 1 for the host), and the host gives each slot back (Release).
//
// Everything is little endian. A packet is a u32 length, then "GHGW", the wire's version, the kind
// and the body. Nothing here does I/O, so it builds and tests anywhere.

#include <cstddef>
#include <cstdint>
#include <cstring>
#include <vector>

namespace Guesthouse
{
namespace Wire
{

// The guest's port: a Hyper-V service ID made from it as a vsock port is ("GH").
constexpr std::uint32_t GuestPort = 0x4748;
constexpr std::uint16_t WireVersion = 1;
constexpr std::uint16_t MessageVersion = 2;
constexpr std::uint16_t KindMessage = 1;
constexpr std::uint16_t KindHandles = 2;
constexpr std::uint16_t KindCursorImage = 5;
constexpr std::uint16_t KindSlotsWanted = 7;
constexpr std::uint16_t MessageFrame = 3;
constexpr std::uint16_t MessageRelease = 4;
constexpr std::uint16_t MessageCursorShape = 7;
constexpr std::uint16_t MessageCursorMove = 8;
constexpr std::uint32_t MostPacket = 1u << 20;
constexpr std::uint32_t MostSlots = 16;
constexpr std::size_t Header = 8;

// DRM fourcc codes, as the frame's descriptor names its format.
constexpr std::uint32_t FourccArgb8888 = 0x34325241; // "AR24"
constexpr std::uint32_t FourccAbgr16161616f = 0x48344241; // "AB4H"

class Writer
{
public:
	void U8(std::uint8_t value) { m_Bytes.push_back(value); }
	void U16(std::uint16_t value) { Put(value, 2); }
	void U32(std::uint32_t value) { Put(value, 4); }
	void U64(std::uint64_t value) { Put(value, 8); }
	void Text(const char (&text)[5]) { m_Bytes.insert(m_Bytes.end(), text, text + 4); }
	std::vector<std::uint8_t>& Bytes() { return m_Bytes; }

private:
	void Put(std::uint64_t value, int bytes)
	{
		for (int i = 0; i < bytes; i++)
		{
			m_Bytes.push_back(static_cast<std::uint8_t>(value >> (8 * i)));
		}
	}

	std::vector<std::uint8_t> m_Bytes;
};

inline std::vector<std::uint8_t> Packet(std::uint16_t kind, const std::vector<std::uint8_t>& body)
{
	Writer writer;
	writer.U32(static_cast<std::uint32_t>(Header + body.size()));
	writer.Text("GHGW");
	writer.U16(WireVersion);
	writer.U16(kind);
	writer.Bytes().insert(writer.Bytes().end(), body.begin(), body.end());
	return writer.Bytes();
}

inline std::vector<std::uint8_t> SlotsWanted(std::uint32_t generation, std::uint32_t slots, std::uint32_t width,
                                             std::uint32_t height, std::uint32_t dxgiFormat, std::uint64_t processId)
{
	Writer body;
	body.U32(generation);
	body.U32(slots);
	body.U32(width);
	body.U32(height);
	body.U32(dxgiFormat);
	body.U64(processId);
	return Packet(KindSlotsWanted, body.Bytes());
}

struct FrameFields
{
	std::uint32_t generation = 0;
	std::uint32_t slot = 0;
	std::uint64_t sequence = 0;
	std::uint32_t width = 0;
	std::uint32_t height = 0;
	std::uint32_t stride = 0;
	std::uint32_t fourcc = FourccArgb8888;
};

// A frame in sRGB (BT.709 primaries, the sRGB transfer, full range), as an ordinary desktop is.
inline std::vector<std::uint8_t> Frame(const FrameFields& frame)
{
	Writer body;
	body.Text("GHFR");
	body.U16(MessageVersion);
	body.U16(MessageFrame);
	body.U32(frame.generation);
	body.U32(frame.slot);
	body.U64(frame.sequence);
	body.U32(frame.width);
	body.U32(frame.height);
	body.U32(frame.stride);
	body.U64(0); // offset
	body.U32(frame.fourcc);
	body.U64(0); // modifier: linear
	body.U8(1);  // BT.709
	body.U8(13); // sRGB
	body.U8(0);  // identity
	body.U8(1);  // full range
	return Packet(KindMessage, body.Bytes());
}

// The cursor's picture: BGRA with straight alpha, `pitch` bytes a row. Its pixels follow in
// CursorImage, with the same shape number.
inline std::vector<std::uint8_t> CursorShape(std::uint32_t shape, std::uint32_t width, std::uint32_t height,
                                             std::uint32_t pitch, std::uint32_t hotX, std::uint32_t hotY)
{
	Writer body;
	body.Text("GHFR");
	body.U16(MessageVersion);
	body.U16(MessageCursorShape);
	for (std::uint32_t number : {shape, width, height, pitch, hotX, hotY, pitch * height})
	{
		body.U32(number);
	}
	return Packet(KindMessage, body.Bytes());
}

inline std::vector<std::uint8_t> CursorImage(std::uint32_t shape, const std::uint8_t* pixels, std::size_t size)
{
	Writer body;
	body.U32(shape);
	body.Bytes().insert(body.Bytes().end(), pixels, pixels + size);
	return Packet(KindCursorImage, body.Bytes());
}

// Where the cursor picture's top left corner is on the screen.
inline std::vector<std::uint8_t> CursorMove(std::int32_t x, std::int32_t y, bool visible, std::uint32_t sdrWhiteNits)
{
	Writer body;
	body.Text("GHFR");
	body.U16(MessageVersion);
	body.U16(MessageCursorMove);
	body.U32(static_cast<std::uint32_t>(x));
	body.U32(static_cast<std::uint32_t>(y));
	body.U8(visible ? 1 : 0);
	body.U32(sdrWhiteNits);
	return Packet(KindMessage, body.Bytes());
}

struct Handles
{
	std::uint32_t generation = 0;
	std::vector<std::uint64_t> handles;
};

struct Release
{
	std::uint32_t generation = 0;
	std::uint32_t slot = 0;
};

// Packets out of the host's byte stream, as they arrive in pieces of any size. Everything from the
// host is checked; after Broken the stream can't be trusted to be at a packet's start again.
class Reader
{
public:
	enum class Got
	{
		Nothing,
		Handles,
		Release,
		Other,
		Broken,
	};

	void Feed(const std::uint8_t* bytes, std::size_t size) { m_Bytes.insert(m_Bytes.end(), bytes, bytes + size); }

	Got Next(Handles& handles, Release& release)
	{
		if (m_Bytes.size() < 4)
		{
			return Got::Nothing;
		}
		const std::uint32_t length = U32At(0);
		if (length > MostPacket || length < Header)
		{
			return Got::Broken;
		}
		if (m_Bytes.size() < 4 + static_cast<std::size_t>(length))
		{
			return Got::Nothing;
		}
		const std::uint8_t* packet = m_Bytes.data() + 4;
		Got got = Got::Broken;
		if (std::memcmp(packet, "GHGW", 4) == 0 && U16(packet + 4) == WireVersion)
		{
			got = Read(U16(packet + 6), packet + Header, length - Header, handles, release);
		}
		m_Bytes.erase(m_Bytes.begin(), m_Bytes.begin() + 4 + length);
		return got;
	}

private:
	static std::uint16_t U16(const std::uint8_t* at) { return static_cast<std::uint16_t>(at[0] | (at[1] << 8)); }
	static std::uint32_t U32(const std::uint8_t* at)
	{
		return static_cast<std::uint32_t>(at[0]) | (static_cast<std::uint32_t>(at[1]) << 8) |
		       (static_cast<std::uint32_t>(at[2]) << 16) | (static_cast<std::uint32_t>(at[3]) << 24);
	}
	static std::uint64_t U64(const std::uint8_t* at) { return U32(at) | (static_cast<std::uint64_t>(U32(at + 4)) << 32); }
	std::uint32_t U32At(std::size_t at) const { return U32(m_Bytes.data() + at); }

	static Got Read(std::uint16_t kind, const std::uint8_t* body, std::uint32_t size, Handles& handles, Release& release)
	{
		if (kind == KindHandles)
		{
			if (size < 8)
			{
				return Got::Broken;
			}
			const std::uint32_t count = U32(body + 4);
			if (count > MostSlots || size != 8 + count * 8)
			{
				return Got::Broken;
			}
			handles.generation = U32(body);
			handles.handles.clear();
			for (std::uint32_t i = 0; i < count; i++)
			{
				handles.handles.push_back(U64(body + 8 + i * 8));
			}
			return Got::Handles;
		}
		if (kind == KindMessage && size >= 8 && std::memcmp(body, "GHFR", 4) == 0 && U16(body + 4) == MessageVersion &&
		    U16(body + 6) == MessageRelease)
		{
			if (size != 16)
			{
				return Got::Broken;
			}
			release.generation = U32(body + 8);
			release.slot = U32(body + 12);
			return Got::Release;
		}
		// Hello, the cursor's wish, a mode, input: a viewer's, which this side doesn't act on.
		return Got::Other;
	}

	std::vector<std::uint8_t> m_Bytes;
};

}
}
