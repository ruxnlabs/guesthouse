#pragma once

#include "HostWire.h"

#include <atomic>
#include <cstdint>
#include <mutex>
#include <thread>
#include <vector>

namespace Guesthouse
{

// The link to a Windows host's viewer: this driver listens on a Hyper-V socket (the guest's port,
// HostWire.h) and the viewer connects, one at a time, as the Linux guests' presenter does. Under
// GPU-PV there is no channel of our own to the host, unlike on the Linux host (KernelEscapeChannel).
//
// One thread accepts, another reads the viewer's packets; a viewer that comes while another is
// served takes over, and the other's stream ends (so its window closes). The swap chain's thread asks for rings, takes free slots and sends
// frames. Nothing the swap chain calls waits on the host: a send that can't go within a short time
// drops the connection instead.
class HvHostLink
{
public:
	// The one link, listening from its first use.
	static HvHostLink& Get();

	// Counts connections: a new viewer means a new ring.
	std::uint64_t Connection() const { return m_Connection.load(); }
	bool Connected() const { return m_Connected.load(); }

	// A ring number no swap chain has used.
	std::uint32_t NextGeneration() { return ++m_Generation; }
	std::uint64_t NextSequence() { return ++m_Sequence; }

	// Asks the viewer to make a ring in this process. Its handles come with TakeHandles.
	bool WantSlots(std::uint32_t generation, std::uint32_t slots, std::uint32_t width, std::uint32_t height,
	               std::uint32_t dxgiFormat);
	// The handles of ring `generation`, once the viewer has sent them; all its slots are free then.
	bool TakeHandles(std::uint32_t generation, std::vector<std::uint64_t>& handles);
	// A free slot of ring `generation`, now not free, or -1.
	int TakeFreeSlot(std::uint32_t generation);
	// A slot taken but not written after all.
	void GiveBackSlot(std::uint32_t generation, std::uint32_t slot);
	bool SendFrame(const Wire::FrameFields& frame);
	// The hardware cursor, from the cursor's own thread. The last shape and place are kept, so a
	// viewer that comes later is told at once.
	void SendCursorShape(std::uint32_t shape, std::uint32_t width, std::uint32_t height, std::uint32_t pitch,
	                     std::uint32_t hotX, std::uint32_t hotY, const std::uint8_t* pixels);
	void SendCursorMove(std::int32_t x, std::int32_t y, bool visible, std::uint32_t sdrWhiteNits);

private:
	HvHostLink();
	~HvHostLink();
	void Run();
	void Serve(std::uintptr_t host);
	bool Send(const std::vector<std::uint8_t>& bytes);
	bool SendLocked(const std::vector<std::uint8_t>& bytes);

	std::thread m_Thread;
	// The viewer being served. A new one takes over: the old one's socket is shut, so its thread ends.
	std::thread m_Serving;
	std::atomic<bool> m_Stopping{false};
	std::atomic<bool> m_Connected{false};
	std::atomic<std::uint64_t> m_Connection{0};
	std::atomic<std::uint32_t> m_Generation{0};
	std::atomic<std::uint64_t> m_Sequence{0};
	// Winsock's SOCKETs, kept as numbers so this header needs no Winsock: ~0 is none.
	std::uintptr_t m_Listener = ~std::uintptr_t{0};

	std::mutex m_Lock;
	std::uintptr_t m_Host = ~std::uintptr_t{0};
	std::uint32_t m_HandlesGeneration = 0;
	std::vector<std::uint64_t> m_Handles;
	bool m_HandlesTaken = true;
	std::uint32_t m_FreeGeneration = 0;
	std::vector<bool> m_Free;
	std::vector<std::uint8_t> m_CursorShape;
	std::vector<std::uint8_t> m_CursorMove;
};

}
