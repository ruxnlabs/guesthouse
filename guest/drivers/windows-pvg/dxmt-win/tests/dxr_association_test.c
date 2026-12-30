// SPDX-License-Identifier: MIT
#include <assert.h>
#include <stdio.h>

enum { LOCAL = 2, D3D12DDI_STATE_SUBOBJECT_TYPE_EXISTING_COLLECTION = 6 };
typedef struct { unsigned Type; const void *pDesc; } RT_SUBOBJECT;
#include "umd12_dxr_association.h"

int main(void)
{
	int root = 1;
	RT_SUBOBJECT parent[] = {{LOCAL, &root}};
	RT_SUBOBJECT sub[] = {{D3D12DDI_STATE_SUBOBJECT_TYPE_EXISTING_COLLECTION, parent},
			      {LOCAL, &root}, {LOCAL, &root}};
	unsigned index = 99;
	assert(rt_association_index(sub, 3, &sub[2], 0, &index) == RT_ASSOC_LOCAL && index == 2);
	// The collection can use the same root as a new export. Matching
	// by root handle would wrongly associate it with the new export.
	assert(rt_association_index(sub, 3, parent, 0, &index) == RT_ASSOC_INHERITED && index == 2);
	assert(rt_association_index(sub + 1, 2, parent, 1, &index) == RT_ASSOC_INHERITED && index == 2);
	assert(rt_association_index(sub + 1, 2, parent, 0, &index) == RT_ASSOC_INVALID);
	puts("DXR DDI local, inherited and invalid associations passed");
}
