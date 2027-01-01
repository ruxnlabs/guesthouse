// SPDX-License-Identifier: MIT
// What SM50Initialize says of a shader, kept in memory and as .rxrf files beside the
// cache of compiled shaders, so that a warm start parses none. Included by wm_shader.c.

struct wm_refl_hdr {
	uint32_t magic;
	uint32_t version;
	uint32_t refl_size;
	uint32_t reserved;
	uint64_t data_hash;
};

struct wm_refl_slot {
	bool valid;
	uint8_t sha[32];
	size_t dxbc_size;
	struct MTL_SHADER_REFLECTION refl;
};

static SRWLOCK refl_mem_lock = SRWLOCK_INIT;
static struct wm_refl_slot refl_mem_slots[REFL_MEM_SLOTS];
static volatile LONG refl_hits;
static volatile LONG refl_misses;

static void hash_refl_key(const uint8_t dxbc_sha[32], size_t dxbc_size, char key_hex[33])
{
	static const char schema[] = "ruxn-air-refl-" WM_AIR_COMPILER_ID;
	struct wm_sha256 ctx;
	uint8_t digest[32];
	int i;

	sha256_init(&ctx);
	sha256_update(&ctx, schema, sizeof(schema));
	HASH_U32(&ctx, AIR_CACHE_VERSION);
	HASH_U32(&ctx, (uint32_t)sizeof(struct MTL_SHADER_REFLECTION));
	sha256_update(&ctx, dxbc_sha, 32);
	HASH_U64(&ctx, dxbc_size);
	sha256_final(&ctx, digest);
	for (i = 0; i < 16; i++)
		snprintf(key_hex + i * 2, 3, "%02x", digest[i]);
}

static uint32_t refl_slot_index(const uint8_t sha[32])
{
	uint32_t idx;

	memcpy(&idx, sha, sizeof(idx));
	return idx & (REFL_MEM_SLOTS - 1u);
}

static bool refl_mem_lookup(const uint8_t sha[32], size_t dxbc_size, struct MTL_SHADER_REFLECTION *out)
{
	uint32_t idx = refl_slot_index(sha);
	bool hit = false;

	AcquireSRWLockShared(&refl_mem_lock);
	if (refl_mem_slots[idx].valid && refl_mem_slots[idx].dxbc_size == dxbc_size &&
	    memcmp(refl_mem_slots[idx].sha, sha, 32) == 0) {
		*out = refl_mem_slots[idx].refl;
		hit = true;
	}
	ReleaseSRWLockShared(&refl_mem_lock);
	return hit;
}

static void refl_mem_insert(const uint8_t sha[32], size_t dxbc_size, const struct MTL_SHADER_REFLECTION *refl)
{
	uint32_t idx = refl_slot_index(sha);

	AcquireSRWLockExclusive(&refl_mem_lock);
	refl_mem_slots[idx].valid = true;
	memcpy(refl_mem_slots[idx].sha, sha, 32);
	refl_mem_slots[idx].dxbc_size = dxbc_size;
	refl_mem_slots[idx].refl = *refl;
	ReleaseSRWLockExclusive(&refl_mem_lock);
}

static bool refl_cache_load(const uint8_t dxbc_sha[32], size_t dxbc_size, struct MTL_SHADER_REFLECTION *out)
{
	char key_hex[33], path[MAX_PATH];
	struct wm_refl_hdr hdr;
	struct MTL_SHADER_REFLECTION refl;
	LARGE_INTEGER file_size;
	HANDLE f;
	DWORD got = 0;

	if (refl_mem_lookup(dxbc_sha, dxbc_size, out))
		return true;
	hash_refl_key(dxbc_sha, dxbc_size, key_hex);
	snprintf(path, sizeof(path), "%s\\%s.rxrf", cache_dir, key_hex);
	f = CreateFileA(path, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_DELETE, NULL,
			OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
	if (f == INVALID_HANDLE_VALUE)
		return false;
	if (!GetFileSizeEx(f, &file_size) ||
	    file_size.QuadPart != (LONGLONG)(sizeof(hdr) + sizeof(refl)) ||
	    !ReadFile(f, &hdr, sizeof(hdr), &got, NULL) || got != sizeof(hdr) ||
	    hdr.magic != AIR_REFL_MAGIC || hdr.version != AIR_CACHE_VERSION ||
	    hdr.refl_size != (uint32_t)sizeof(refl) ||
	    !ReadFile(f, &refl, sizeof(refl), &got, NULL) || got != sizeof(refl) ||
	    cache_hash64(&refl, sizeof(refl)) != hdr.data_hash) {
		CloseHandle(f);
		return false;
	}
	wm_aircache_touch_handle_if_old(f, path);
	CloseHandle(f);
	refl_mem_insert(dxbc_sha, dxbc_size, &refl);
	*out = refl;
	return true;
}

static void refl_cache_store(const uint8_t dxbc_sha[32], size_t dxbc_size,
			     const struct MTL_SHADER_REFLECTION *refl)
{
	char key_hex[33], final_path[MAX_PATH], tmp_path[MAX_PATH];
	struct wm_refl_hdr hdr;
	HANDLE f;
	DWORD wrote = 0;
	BOOL ok;

	refl_mem_insert(dxbc_sha, dxbc_size, refl);
	hash_refl_key(dxbc_sha, dxbc_size, key_hex);
	snprintf(final_path, sizeof(final_path), "%s\\%s.rxrf", cache_dir, key_hex);
	snprintf(tmp_path, sizeof(tmp_path), "%s\\%s.tmp.%lu.%lu", cache_dir, key_hex,
		 (unsigned long)GetCurrentProcessId(), (unsigned long)GetCurrentThreadId());
	f = CreateFileA(tmp_path, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, NULL);
	if (f == INVALID_HANDLE_VALUE)
		return;
	hdr.magic = AIR_REFL_MAGIC;
	hdr.version = AIR_CACHE_VERSION;
	hdr.refl_size = (uint32_t)sizeof(*refl);
	hdr.reserved = 0;
	hdr.data_hash = cache_hash64(refl, sizeof(*refl));
	ok = WriteFile(f, &hdr, sizeof(hdr), &wrote, NULL) && wrote == sizeof(hdr) &&
	     WriteFile(f, refl, (DWORD)sizeof(*refl), &wrote, NULL) && wrote == (DWORD)sizeof(*refl);
	CloseHandle(f);
	if (!ok || !MoveFileExA(tmp_path, final_path, MOVEFILE_REPLACE_EXISTING))
		DeleteFileA(tmp_path);
}
