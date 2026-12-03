#pragma once

#include "HvHostLink.h"

#include <d3d11_1.h>
#include <dxgi.h>
#include <wrl/client.h>

#include <cstdint>
#include <vector>

namespace Guesthouse
{

// Each frame to a Windows host's viewer, through slots the host made (HvHostLink, HostWire.h). The
// same two calls as HostExporter, which does the Linux host's part beside it; each does nothing
// when its host isn't there.
//
//   Process    a free slot, its keyed mutex at key 0, one GPU copy of Windows' surface into it, the
//              key let go as 1, a flush. Windows gets its surface back after this.
//   Announce   the frame to the viewer.
//
// The first version copies the surface as it is: SDR, no colour transform, no cursor in the
// frames (the viewer shows its own pointer). Nothing here waits on the host.
class HvExporter
{
public:
	HvExporter(ID3D11Device* device, ID3D11DeviceContext* context);

	void Process(IDXGIResource* acquired);
	void Announce();

private:
	struct Slot
	{
		Microsoft::WRL::ComPtr<ID3D11Texture2D> texture;
		Microsoft::WRL::ComPtr<IDXGIKeyedMutex> mutex;
	};

	bool EnsureRing(const D3D11_TEXTURE2D_DESC& surface);
	bool OpenSlots(const std::vector<std::uint64_t>& handles);

	Microsoft::WRL::ComPtr<ID3D11Device1> m_Device;
	Microsoft::WRL::ComPtr<ID3D11DeviceContext> m_Context;
	HvHostLink& m_Link;

	std::uint64_t m_Connection = 0;
	std::uint32_t m_Generation = 0;
	std::uint32_t m_Width = 0;
	std::uint32_t m_Height = 0;
	DXGI_FORMAT m_Format = DXGI_FORMAT_UNKNOWN;
	bool m_Asked = false;
	bool m_Broken = false;
	std::vector<Slot> m_Slots;

	// What Announce owes the viewer for the frame Process wrote.
	bool m_FramePending = false;
	Wire::FrameFields m_Frame;
};

}
