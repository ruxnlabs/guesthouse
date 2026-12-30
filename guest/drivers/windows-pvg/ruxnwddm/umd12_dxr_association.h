// SPDX-License-Identifier: MIT
// Included after the DDI subobject type. An exported function summary
// may point into the linked collection or parent instead of this array.
// DXMT already retains those bindings with the originating state object.
#pragma once

enum rt_association { RT_ASSOC_INVALID, RT_ASSOC_LOCAL, RT_ASSOC_INHERITED };

static inline enum rt_association rt_association_index(const RT_SUBOBJECT *src, unsigned count,
						       const RT_SUBOBJECT *target, int parent, unsigned *index)
{
	int linked = parent;
	for (unsigned i = 0; i < count; ++i) {
		if (&src[i] == target) {
			*index = i;
			return RT_ASSOC_LOCAL;
		}
		if (src[i].Type == D3D12DDI_STATE_SUBOBJECT_TYPE_EXISTING_COLLECTION)
			linked = 1;
	}
	return linked ? RT_ASSOC_INHERITED : RT_ASSOC_INVALID;
}
