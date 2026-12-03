// The frame wire's bytes, as the Rust crate pins them (shared/frames/src/wire/tests.rs). Change one, change both.
#include "check.h"
#include "../GuesthouseDisplay/Guesthouse/HostWire.h"

#include <string>

using namespace Guesthouse::Wire;

static std::string Hex(const std::vector<std::uint8_t>& bytes)
{
	static const char digits[] = "0123456789abcdef";
	std::string text;
	for (std::uint8_t byte : bytes)
	{
		text += digits[byte >> 4];
		text += digits[byte & 15];
	}
	return text;
}

static std::vector<std::uint8_t> Bytes(const std::string& hex)
{
	std::vector<std::uint8_t> bytes;
	for (std::size_t i = 0; i + 1 < hex.size(); i += 2)
	{
		bytes.push_back(static_cast<std::uint8_t>(std::stoi(hex.substr(i, 2), nullptr, 16)));
	}
	return bytes;
}

static void SlotsWantedIsTheRustBytes()
{
	CHECK(Hex(SlotsWanted(1, 3, 1920, 1080, 87, 0x4a0)) ==
	      "24000000" "47484757" "0100" "0700" "01000000" "03000000" "80070000" "38040000" "57000000" "a004000000000000");
}

static void FrameIsTheRustBytes()
{
	FrameFields frame;
	frame.generation = 1;
	frame.slot = 2;
	frame.sequence = 5;
	frame.width = 1920;
	frame.height = 1080;
	frame.stride = 7680;
	CHECK(Hex(Frame(frame)) ==
	      "44000000" "47484757" "0100" "0100" "47484652" "0200" "0300" "01000000" "02000000" "0500000000000000"
	      "80070000" "38040000" "001e0000" "0000000000000000" "41523234" "0000000000000000" "010d0001");
}

static void ReleaseAndHandlesReadInPieces()
{
	const auto release = Bytes("18000000" "47484757" "0100" "0100" "47484652" "0200" "0400" "01000000" "02000000");
	Handles handles;
	Release got;
	Reader reader;
	reader.Feed(release.data(), 10);
	CHECK(reader.Next(handles, got) == Reader::Got::Nothing);
	reader.Feed(release.data() + 10, release.size() - 10);
	CHECK(reader.Next(handles, got) == Reader::Got::Release);
	CHECK(got.generation == 1 && got.slot == 2);
	CHECK(reader.Next(handles, got) == Reader::Got::Nothing);

	const auto two = Bytes("20000000" "47484757" "0100" "0200" "07000000" "02000000" "2407000000000000" "2807000000000000");
	reader.Feed(two.data(), two.size());
	CHECK(reader.Next(handles, got) == Reader::Got::Handles);
	CHECK(handles.generation == 7 && handles.handles.size() == 2 && handles.handles[1] == 0x728);
}

static void WhatTheHostMayNotSendIsBroken()
{
	Handles handles;
	Release got;
	Reader tooMany;
	const auto many = Bytes("10000000" "47484757" "0100" "0200" "01000000" "11000000");
	tooMany.Feed(many.data(), many.size());
	CHECK(tooMany.Next(handles, got) == Reader::Got::Broken);
	Reader huge;
	const auto big = Bytes("00002000");
	huge.Feed(big.data(), big.size());
	CHECK(huge.Next(handles, got) == Reader::Got::Broken);
	Reader other;
	const auto mode = Bytes("14000000" "47484757" "0100" "0400" "00050000" "20030000" "00000000");
	other.Feed(mode.data(), mode.size());
	CHECK(other.Next(handles, got) == Reader::Got::Other);
}

static void TheCursorIsTheRustBytes()
{
	CHECK(Hex(CursorShape(4, 2, 1, 8, 1, 0)) == "2c000000" "47484757" "0100" "0100" "47484652" "0200" "0700"
	                                             "04000000" "02000000" "01000000" "08000000" "01000000" "00000000" "08000000");
	const std::uint8_t pixels[] = {1, 2, 3, 4, 5, 6, 7, 8};
	CHECK(Hex(CursorImage(4, pixels, sizeof pixels)) == "14000000" "47484757" "0100" "0500" "04000000" "0102030405060708");
	CHECK(Hex(CursorMove(-3, 20, true, 80)) ==
	      "1d000000" "47484757" "0100" "0100" "47484652" "0200" "0800" "fdffffff" "14000000" "01" "50000000");
}

int main()
{
	TheCursorIsTheRustBytes();
	SlotsWantedIsTheRustBytes();
	FrameIsTheRustBytes();
	ReleaseAndHandlesReadInPieces();
	WhatTheHostMayNotSendIsBroken();
	std::printf(failures ? "host_wire_test: %d failed\n" : "host_wire_test: all passed\n", failures);
	return failures ? 1 : 0;
}
