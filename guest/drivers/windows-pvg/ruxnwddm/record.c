// SPDX-License-Identifier: GPL-2.0-only OR MIT
//
// Writes what the driver saw under its service key's Parameters
// (HKLM\SYSTEM\CurrentControlSet\Services\ruxnwddm\Parameters), so it can
// be read with reg.exe and no debugger, as ruxnpvg's record.c does. Best
// effort: a value that cannot be written never fails the device. Call at
// PASSIVE_LEVEL only.

#include "ruxnwddm.h"

#define POOL_TAG	'rwxR'

static UNICODE_STRING parameters;	// the absolute path of the key
static const WCHAR parameters_suffix[] = L"\\Parameters";

// A separate key lets the desktop listener wait for new mode requests without
// waking up on the diagnostic counters stored in Parameters.
static HANDLE display_key;
static UNICODE_STRING mode_name = RTL_CONSTANT_STRING(L"ResizeMode");

static void open_display_key(void)
{
	UNICODE_STRING display = RTL_CONSTANT_STRING(L"Display");
	OBJECT_ATTRIBUTES attrs;
	HANDLE parent;

	InitializeObjectAttributes(&attrs, &parameters, OBJ_KERNEL_HANDLE | OBJ_CASE_INSENSITIVE, NULL, NULL);
	if (!NT_SUCCESS(ZwOpenKey(&parent, KEY_CREATE_SUB_KEY, &attrs)))
		return;
	InitializeObjectAttributes(&attrs, &display, OBJ_KERNEL_HANDLE | OBJ_CASE_INSENSITIVE, parent, NULL);
	if (NT_SUCCESS(ZwCreateKey(&display_key, KEY_SET_VALUE, &attrs, 0, NULL, REG_OPTION_VOLATILE, NULL)))
		ZwDeleteValueKey(display_key, &mode_name);
	ZwClose(parent);
}

NTSTATUS ruxnwddm_record_init(PUNICODE_STRING registry_path)
{
	USHORT bytes = registry_path->Length + sizeof(parameters_suffix);

	parameters.Buffer = ExAllocatePool2(POOL_FLAG_PAGED, bytes, POOL_TAG);
	if (!parameters.Buffer)
		return STATUS_NO_MEMORY;
	parameters.Length = 0;
	parameters.MaximumLength = bytes;
	RtlCopyUnicodeString(&parameters, registry_path);
	RtlAppendUnicodeToString(&parameters, parameters_suffix);
	RtlCreateRegistryKey(RTL_REGISTRY_ABSOLUTE, parameters.Buffer);
	open_display_key();
	return STATUS_SUCCESS;
}

void ruxnwddm_record_free(void)
{
	if (display_key) {
		ZwClose(display_key);
		display_key = NULL;
	}
	if (parameters.Buffer)
		ExFreePoolWithTag(parameters.Buffer, POOL_TAG);
	RtlZeroMemory(&parameters, sizeof(parameters));
}

void ruxnwddm_record_mode(const RUXNWDDM_MODE *mode)
{
	if (display_key)
		ZwSetValueKey(display_key, &mode_name, 0, REG_BINARY, (PVOID)mode, sizeof(*mode));
}

void ruxnwddm_record_ulong(PCWSTR name, ULONG value)
{
	if (parameters.Buffer)
		RtlWriteRegistryValue(RTL_REGISTRY_ABSOLUTE, parameters.Buffer, name, REG_DWORD,
				      &value, sizeof(value));
}

void ruxnwddm_record_ulong64(PCWSTR name, ULONG64 value)
{
	if (parameters.Buffer)
		RtlWriteRegistryValue(RTL_REGISTRY_ABSOLUTE, parameters.Buffer, name, REG_QWORD,
				      &value, sizeof(value));
}

// Reads a number under Parameters; `fallback` if it is missing or fails.
ULONG ruxnwddm_record_read_default(PCWSTR name, ULONG fallback)
{
	RTL_QUERY_REGISTRY_TABLE query[2];
	ULONG value = fallback;
	ULONG none = fallback;

	if (!parameters.Buffer)
		return fallback;
	RtlZeroMemory(query, sizeof(query));
	query[0].Flags = RTL_QUERY_REGISTRY_DIRECT | RTL_QUERY_REGISTRY_TYPECHECK;
	query[0].Name = (PWSTR)name;
	query[0].EntryContext = &value;
	query[0].DefaultType = (REG_DWORD << RTL_QUERY_REGISTRY_TYPECHECK_SHIFT) | REG_DWORD;
	query[0].DefaultData = &none;
	query[0].DefaultLength = sizeof(none);
	if (!NT_SUCCESS(RtlQueryRegistryValues(RTL_REGISTRY_ABSOLUTE, parameters.Buffer, query,
					       NULL, NULL)))
		return fallback;
	return value;
}

ULONG ruxnwddm_record_read(PCWSTR name)
{
	return ruxnwddm_record_read_default(name, 0);
}

// Adds one to a counter kept across starts and boots and returns it. A
// missing value counts as zero.
ULONG ruxnwddm_record_count(PCWSTR name)
{
	ULONG count = ruxnwddm_record_read(name) + 1;

	ruxnwddm_record_ulong(name, count);
	return count;
}

// Records a DDI's failure under its name, and passes the status on. The
// graphics kernel's own log gives only the last status of a failed start;
// this says which call gave it. "Not supported" is an answer, not a fault.
NTSTATUS ruxnwddm_note(PCWSTR name, NTSTATUS status)
{
	if (!NT_SUCCESS(status) && status != STATUS_NOT_SUPPORTED) {
		ruxnwddm_record_ulong(name, (ULONG)status);
		ruxnwddm_record_count(L"Failures");
	}
	return status;
}
