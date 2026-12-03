#include "HvExporter.h"

#include "..\Logging\Logger.h"

#include <string>

using Microsoft::WRL::ComPtr;

namespace Guesthouse
{

namespace
{

// Slots in a ring: one the viewer shows, one it may still be reading, one to write.
constexpr std::uint32_t RingSlots = 3;
// The guest writes holding key 0 and lets go as 1; the host reads holding 1 and gives back 0.
constexpr UINT64 WriteKey = 0;
constexpr UINT64 ReadKey = 1;

std::uint32_t BytesPerPixel(DXGI_FORMAT format)
{
	return format == DXGI_FORMAT_R16G16B16A16_FLOAT ? 8 : 4;
}

std::uint32_t Fourcc(DXGI_FORMAT format)
{
	return format == DXGI_FORMAT_R16G16B16A16_FLOAT ? Wire::FourccAbgr16161616f : Wire::FourccArgb8888;
}

}

HvExporter::HvExporter(ID3D11Device* device, ID3D11DeviceContext* context)
	: m_Context(context), m_Link(HvHostLink::Get())
{
	// Opening the host's slots by their NT handles needs the 11.1 device.
	if (FAILED(device->QueryInterface(IID_PPV_ARGS(&m_Device))))
	{
		VDD_LOG_ERROR("[Guesthouse] No ID3D11Device1: the Windows host's viewer gets no frames");
		m_Broken = true;
	}
}

void HvExporter::Note(const char* why)
{
	if (why != m_LastNote)
	{
		m_LastNote = why;
		VDD_LOG_INFO_STREAM("[Guesthouse] Windows host's viewer: " << why << " (ring " << m_Generation << ")");
	}
}

bool HvExporter::OpenSlots(const std::vector<std::uint64_t>& handles)
{
	m_Slots.clear();
	for (std::uint64_t handle : handles)
	{
		Slot slot;
		// Ours from here: closed with the slot.
		slot.handle = OwnedHandle(reinterpret_cast<HANDLE>(handle));
		HRESULT hr = m_Device->OpenSharedResource1(slot.handle.Get(), IID_PPV_ARGS(&slot.texture));
		if (SUCCEEDED(hr))
		{
			hr = slot.texture.As(&slot.mutex);
		}
		if (FAILED(hr))
		{
			VDD_LOG_ERROR_STREAM("[Guesthouse] Opening the host's slot " << m_Slots.size() << " failed: 0x" << std::hex << hr);
			m_Slots.clear();
			return false;
		}
		m_Slots.push_back(std::move(slot));
	}
	VDD_LOG_INFO_STREAM("[Guesthouse] The host's ring " << m_Generation << ": " << m_Slots.size() << " slots open");
	return true;
}

bool HvExporter::EnsureRing(const D3D11_TEXTURE2D_DESC& surface)
{
	const std::uint64_t connection = m_Link.Connection();
	const bool same = connection == m_Connection && surface.Width == m_Width && surface.Height == m_Height &&
	                  surface.Format == m_Format;
	if (!same)
	{
		// A new viewer or a new mode: a new ring, which the viewer makes.
		m_Connection = connection;
		m_Width = surface.Width;
		m_Height = surface.Height;
		m_Format = surface.Format;
		m_Generation = m_Link.NextGeneration();
		m_Slots.clear();
		m_Asked = m_Link.WantSlots(m_Generation, RingSlots, m_Width, m_Height, static_cast<std::uint32_t>(m_Format));
		Note(m_Asked ? "asked for a ring" : "couldn't ask for a ring");
		return false;
	}
	if (m_Slots.empty())
	{
		std::vector<std::uint64_t> handles;
		if (!m_Asked || !m_Link.TakeHandles(m_Generation, handles))
		{
			Note("waiting for the ring's handles");
			return false;
		}
		return OpenSlots(handles);
	}
	return true;
}

void HvExporter::Process(IDXGIResource* acquired)
{
	m_FramePending = false;
	if (m_Broken || !acquired || !m_Link.Connected())
	{
		return;
	}
	ComPtr<ID3D11Texture2D> surface;
	if (FAILED(acquired->QueryInterface(IID_PPV_ARGS(&surface))))
	{
		return;
	}
	D3D11_TEXTURE2D_DESC description = {};
	surface->GetDesc(&description);
	if (!EnsureRing(description))
	{
		return;
	}
	const int slot = m_Link.TakeFreeSlot(m_Generation);
	if (slot < 0)
	{
		Note("no free slot");
		return;
	}
	Slot& target = m_Slots[static_cast<std::size_t>(slot)];
	// No wait. The slot is free by the host's word, so its key is 0 (the host read it and gave it
	// back) or still 1 (the host passed its frame over unread, so never took it): either is ours.
	const HRESULT write = target.mutex->AcquireSync(WriteKey, 0);
	const HRESULT read = write == S_OK ? S_OK : target.mutex->AcquireSync(ReadKey, 0);
	if (write != S_OK && read != S_OK)
	{
		if (m_LastNote != nullptr && std::string(m_LastNote) != "a free slot's key wasn't there")
		{
			VDD_LOG_INFO_STREAM("[Guesthouse] Windows host's viewer: slot " << slot << " key 0: 0x" << std::hex
			                    << static_cast<unsigned long>(write) << ", key 1: 0x" << static_cast<unsigned long>(read));
		}
		Note("a free slot's key wasn't there");
		m_Link.GiveBackSlot(m_Generation, static_cast<std::uint32_t>(slot));
		return;
	}
	m_Context->CopyResource(target.texture.Get(), surface.Get());
	target.mutex->ReleaseSync(ReadKey);
	m_Context->Flush();

	Note("sending frames");
	m_FramePending = true;
	m_Frame.generation = m_Generation;
	m_Frame.slot = static_cast<std::uint32_t>(slot);
	m_Frame.sequence = m_Link.NextSequence();
	m_Frame.width = m_Width;
	m_Frame.height = m_Height;
	m_Frame.stride = m_Width * BytesPerPixel(m_Format);
	m_Frame.fourcc = Fourcc(m_Format);
}

void HvExporter::Announce()
{
	if (!m_FramePending)
	{
		return;
	}
	m_FramePending = false;
	m_Link.SendFrame(m_Frame);
}

}
