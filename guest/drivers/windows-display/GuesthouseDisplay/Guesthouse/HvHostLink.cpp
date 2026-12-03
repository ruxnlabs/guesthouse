#include <winsock2.h>

#include "HvHostLink.h"

#include "..\Logging\Logger.h"

namespace Guesthouse
{

namespace
{

// hvsocket.h's, written out: the SDK headers this builds with don't all have it.
constexpr int AfHyperV = 34;
constexpr int HvProtocolRaw = 1;
struct SockaddrHv
{
	ADDRESS_FAMILY Family;
	USHORT Reserved;
	GUID VmId;
	GUID ServiceId;
};

// A vsock port as a Hyper-V service ID: the port, then a fixed tail.
GUID PortService(std::uint32_t port)
{
	return GUID{port, 0xFACB, 0x11E6, {0xBD, 0x58, 0x64, 0x00, 0x6A, 0x79, 0x86, 0xD3}};
}

// How long a send to the host may take before the connection is dropped: the swap chain's loop is
// waiting on it.
constexpr DWORD SendPatience = 50;

}

HvHostLink& HvHostLink::Get()
{
	// Never destroyed: it lives as long as the driver's process, and joining its thread while the
	// DLL unloads would wait on the loader lock.
	static HvHostLink* link = new HvHostLink();
	return *link;
}

HvHostLink::HvHostLink()
{
	WSADATA data = {};
	if (WSAStartup(MAKEWORD(2, 2), &data) != 0)
	{
		VDD_LOG_ERROR("[Guesthouse] Hyper-V socket: Winsock didn't start");
		return;
	}
	m_Thread = std::thread([this] { Run(); });
}

HvHostLink::~HvHostLink()
{
	m_Stopping = true;
	{
		std::lock_guard<std::mutex> lock(m_Lock);
		if (m_Host != static_cast<std::uintptr_t>(INVALID_SOCKET))
		{
			shutdown(static_cast<SOCKET>(m_Host), SD_BOTH);
		}
	}
	if (m_Listener != static_cast<std::uintptr_t>(INVALID_SOCKET))
	{
		closesocket(static_cast<SOCKET>(m_Listener));
	}
	if (m_Thread.joinable())
	{
		m_Thread.join();
	}
	WSACleanup();
}

void HvHostLink::Run()
{
	const SOCKET listener = socket(AfHyperV, SOCK_STREAM, HvProtocolRaw);
	m_Listener = static_cast<std::uintptr_t>(listener);
	if (listener == INVALID_SOCKET)
	{
		VDD_LOG_ERROR_STREAM("[Guesthouse] Hyper-V socket: can't make one: " << WSAGetLastError());
		return;
	}
	SockaddrHv address = {};
	address.Family = AfHyperV;
	address.VmId = GUID{}; // any partition: the host
	address.ServiceId = PortService(Wire::GuestPort);
	if (bind(listener, reinterpret_cast<sockaddr*>(&address), sizeof address) == SOCKET_ERROR ||
	    listen(listener, 1) == SOCKET_ERROR)
	{
		VDD_LOG_ERROR_STREAM("[Guesthouse] Hyper-V socket: can't listen on the guest's port: " << WSAGetLastError());
		return;
	}
	VDD_LOG_INFO("[Guesthouse] Hyper-V socket: listening for a viewer");
	while (!m_Stopping)
	{
		const SOCKET host = accept(listener, nullptr, nullptr);
		if (host == INVALID_SOCKET)
		{
			if (m_Stopping)
			{
				break;
			}
			Sleep(100);
			continue;
		}
		// The newest viewer wins: the one being served is shut, its thread let finish, and the new
		// one served in its place. A viewer left open behind another gets nothing otherwise.
		{
			std::lock_guard<std::mutex> lock(m_Lock);
			if (m_Host != static_cast<std::uintptr_t>(INVALID_SOCKET))
			{
				shutdown(static_cast<SOCKET>(m_Host), SD_BOTH);
			}
		}
		if (m_Serving.joinable())
		{
			m_Serving.join();
		}
		m_Serving = std::thread([this, host] { Serve(static_cast<std::uintptr_t>(host)); });
	}
}

void HvHostLink::Serve(std::uintptr_t hostNumber)
{
	const SOCKET host = static_cast<SOCKET>(hostNumber);
	const DWORD patience = SendPatience;
	setsockopt(host, SOL_SOCKET, SO_SNDTIMEO, reinterpret_cast<const char*>(&patience), sizeof patience);
	{
		std::lock_guard<std::mutex> lock(m_Lock);
		m_Host = static_cast<std::uintptr_t>(host);
		m_Handles.clear();
		m_HandlesTaken = true;
		m_Free.clear();
		// The cursor as it is now: its own thread only says when it changes.
		if (!m_CursorShape.empty())
		{
			SendLocked(m_CursorShape);
		}
		if (!m_CursorMove.empty())
		{
			SendLocked(m_CursorMove);
		}
	}
	m_Connection++;
	m_Connected = true;
	VDD_LOG_INFO("[Guesthouse] Hyper-V socket: a viewer came");

	Wire::Reader reader;
	std::vector<std::uint8_t> buffer(64 * 1024);
	for (;;)
	{
		const int read = recv(host, reinterpret_cast<char*>(buffer.data()), static_cast<int>(buffer.size()), 0);
		if (read <= 0)
		{
			break;
		}
		reader.Feed(buffer.data(), static_cast<std::size_t>(read));
		Wire::Handles handles;
		Wire::Release release;
		Wire::Reader::Got got;
		bool broken = false;
		while ((got = reader.Next(handles, release)) != Wire::Reader::Got::Nothing)
		{
			std::lock_guard<std::mutex> lock(m_Lock);
			if (got == Wire::Reader::Got::Broken)
			{
				broken = true;
				break;
			}
			if (got == Wire::Reader::Got::Handles)
			{
				m_HandlesGeneration = handles.generation;
				m_Handles = handles.handles;
				m_HandlesTaken = false;
				VDD_LOG_INFO_STREAM("[Guesthouse] Hyper-V socket: handles for ring " << handles.generation << ", "
				                    << handles.handles.size() << " slots");
			}
			else if (got == Wire::Reader::Got::Release && release.generation == m_FreeGeneration &&
			         release.slot < m_Free.size())
			{
				m_Free[release.slot] = true;
			}
		}
		if (broken)
		{
			VDD_LOG_WARNING("[Guesthouse] Hyper-V socket: the viewer sent what can't be read");
			break;
		}
	}
	m_Connected = false;
	{
		std::lock_guard<std::mutex> lock(m_Lock);
		m_Host = static_cast<std::uintptr_t>(INVALID_SOCKET);
		m_Free.clear();
	}
	closesocket(host);
	VDD_LOG_INFO("[Guesthouse] Hyper-V socket: the viewer went");
}

bool HvHostLink::Send(const std::vector<std::uint8_t>& bytes)
{
	std::lock_guard<std::mutex> lock(m_Lock);
	return SendLocked(bytes);
}

bool HvHostLink::SendLocked(const std::vector<std::uint8_t>& bytes)
{
	const SOCKET host = static_cast<SOCKET>(m_Host);
	if (host == INVALID_SOCKET)
	{
		return false;
	}
	std::size_t sent = 0;
	while (sent < bytes.size())
	{
		const int wrote = send(host, reinterpret_cast<const char*>(bytes.data() + sent),
		                       static_cast<int>(bytes.size() - sent), 0);
		if (wrote <= 0)
		{
			// Too slow or gone: the reading thread sees the end and starts listening again.
			shutdown(host, SD_BOTH);
			return false;
		}
		sent += static_cast<std::size_t>(wrote);
	}
	return true;
}

bool HvHostLink::WantSlots(std::uint32_t generation, std::uint32_t slots, std::uint32_t width, std::uint32_t height,
                           std::uint32_t dxgiFormat)
{
	return Send(Wire::SlotsWanted(generation, slots, width, height, dxgiFormat, GetCurrentProcessId()));
}

bool HvHostLink::TakeHandles(std::uint32_t generation, std::vector<std::uint64_t>& handles)
{
	std::lock_guard<std::mutex> lock(m_Lock);
	if (m_HandlesTaken || m_HandlesGeneration != generation)
	{
		return false;
	}
	handles = m_Handles;
	m_HandlesTaken = true;
	m_FreeGeneration = generation;
	m_Free.assign(handles.size(), true);
	return true;
}

int HvHostLink::TakeFreeSlot(std::uint32_t generation)
{
	std::lock_guard<std::mutex> lock(m_Lock);
	if (generation != m_FreeGeneration)
	{
		return -1;
	}
	for (std::size_t slot = 0; slot < m_Free.size(); slot++)
	{
		if (m_Free[slot])
		{
			m_Free[slot] = false;
			return static_cast<int>(slot);
		}
	}
	return -1;
}

void HvHostLink::GiveBackSlot(std::uint32_t generation, std::uint32_t slot)
{
	std::lock_guard<std::mutex> lock(m_Lock);
	if (generation == m_FreeGeneration && slot < m_Free.size())
	{
		m_Free[slot] = true;
	}
}

bool HvHostLink::SendFrame(const Wire::FrameFields& frame)
{
	return Send(Wire::Frame(frame));
}

void HvHostLink::SendCursorShape(std::uint32_t shape, std::uint32_t width, std::uint32_t height, std::uint32_t pitch,
                                 std::uint32_t hotX, std::uint32_t hotY, const std::uint8_t* pixels)
{
	std::vector<std::uint8_t> bytes = Wire::CursorShape(shape, width, height, pitch, hotX, hotY);
	const std::vector<std::uint8_t> image = Wire::CursorImage(shape, pixels, static_cast<std::size_t>(pitch) * height);
	bytes.insert(bytes.end(), image.begin(), image.end());
	std::lock_guard<std::mutex> lock(m_Lock);
	m_CursorShape = bytes;
	SendLocked(bytes);
}

void HvHostLink::SendCursorMove(std::int32_t x, std::int32_t y, bool visible, std::uint32_t sdrWhiteNits)
{
	std::vector<std::uint8_t> bytes = Wire::CursorMove(x, y, visible, sdrWhiteNits);
	std::lock_guard<std::mutex> lock(m_Lock);
	m_CursorMove = bytes;
	SendLocked(bytes);
}

}
