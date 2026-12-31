// SPDX-License-Identifier: MIT
//
// d3d11tri's checks beside its triangle (d3d11occl.c).

#ifndef D3D11OCCL_H
#define D3D11OCCL_H

#define CHECK(what, call)                                                   \
	do {                                                                \
		HRESULT hr_ = (call);                                       \
		if (FAILED(hr_)) {                                          \
			printf("d3d11tri: %s: 0x%08lx\n", what, hr_);       \
			return 1;                                           \
		}                                                           \
	} while (0)

int d3d11_occlusion(ID3D11Device *device, ID3D11DeviceContext *context, ID3D11Resource *target,
		    ID3D11Resource *staging, unsigned long lit);

int d3d11_visibility(ID3D11Device *device, ID3D11DeviceContext *context, ID3D11Resource *target,
		     ID3D11Resource *staging, ULONG lit, ULONG clear);

void d3d11_uav_formats(ID3D11Device *device);

int d3d11_x8mips(ID3D11Device *device, ID3D11DeviceContext *context);

#endif
