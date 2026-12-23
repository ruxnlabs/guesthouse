// SPDX-License-Identifier: GPL-2.0-only OR MIT
// Dxgkrnl captures the private escape bytes. Never follow a user pointer
// or pass a caller's buffer, thread handle or host session id to KosmVdec.
#include "pvg.h"
#include <bcrypt.h>
#include "vdec_mux.h"

#define VIDEO_TAG 'vwxR'
#define VIDEO_MS 10000LL

struct video_io {
	IO_STATUS_BLOCK status;
	UCHAR bytes[65536];
};

struct video_port {
	struct video_mux mux;
	HANDLE file;
	PFILE_OBJECT object;
	struct video_io *io;
	ULONGLONG deadline;
	BOOLEAN pending;
};

static void *video_alloc(uint32_t size)
{
	return ExAllocatePool2(POOL_FLAG_PAGED, size, VIDEO_TAG);
}

static void video_release(void *data)
{
	ExFreePoolWithTag(data, VIDEO_TAG);
}

// KosmStream uses buffered overlapped I/O. The file object signals the
// one outstanding request. Cancellation can complete after the timeout.
static BOOLEAN completed(struct video_port *p)
{
	LARGE_INTEGER left;
	LONGLONG remaining = (LONGLONG)(p->deadline - KeQueryInterruptTime());

	left.QuadPart = remaining > 0 ? -remaining : 0;
	if (KeWaitForSingleObject(&p->object->Event, Executive, KernelMode, FALSE, &left) != STATUS_SUCCESS)
		return FALSE;
	if (p->io->status.Status == STATUS_PENDING) return FALSE;
	p->pending = FALSE;
	return TRUE;
}

static uint32_t exchange(struct video_port *p, int write, UCHAR *ptr, uint32_t len)
{
	struct video_io *io = p->io;
	LARGE_INTEGER offset = {0};
	ULONG take = min(len, sizeof(io->bytes));
	NTSTATUS status;

	if (KeQueryInterruptTime() >= p->deadline) return 0;
	io->status.Status = STATUS_PENDING;
	io->status.Information = 0;
	if (write) {
		RtlCopyMemory(io->bytes, ptr, take);
		status = ZwWriteFile(p->file, NULL, NULL, NULL, &io->status, io->bytes, take, &offset, NULL);
	} else {
		status = ZwReadFile(p->file, NULL, NULL, NULL, &io->status, io->bytes, take, &offset, NULL);
	}
	if (status == STATUS_PENDING) {
		p->pending = TRUE;
		if (!completed(p)) return 0;
	}
	if (!NT_SUCCESS(status) || !NT_SUCCESS(io->status.Status) ||
	    !io->status.Information || io->status.Information > take) return 0;
	return (uint32_t)io->status.Information;
}

static uint32_t receive(void *ctx, const uint8_t **data)
{
	struct video_port *p = ctx;
	*data = p->io->bytes;
	return exchange(p, 0, NULL, sizeof(p->io->bytes));
}

static int transfer(void *ctx, int write, void *data, uint32_t len)
{
	struct video_port *p = ctx;
	UCHAR *ptr = data;

	while (len) {
		uint32_t take = exchange(p, write, ptr, len);
		if (!take) return 0;
		if (ptr) {
			if (!write) RtlCopyMemory(ptr, p->io->bytes, take);
			ptr += take;
		}
		len -= take;
	}
	return 1;
}

static void disconnect(struct video_port *p)
{
	video_reset(&p->mux);
	if (p->file) {
		ZwClose(p->file);
		p->file = NULL;
		if (p->pending) p->deadline = KeQueryInterruptTime() + 250 * VIDEO_MS;
	}
	if (p->pending && !completed(p)) return;
	if (p->object) {
		ObDereferenceObject(p->object);
		p->object = NULL;
	}
}

static NTSTATUS connect_port(struct video_port *p)
{
	UNICODE_STRING path = RTL_CONSTANT_STRING(L"\\Device\\KosmVdec");
	OBJECT_ATTRIBUTES attrs;
	IO_STATUS_BLOCK iosb;
	NTSTATUS status;

	if (p->object) {
		disconnect(p);
		if (p->pending) return STATUS_IO_TIMEOUT;
	}
	if (!NT_SUCCESS(BCryptGenRandom(NULL, (PUCHAR)&p->mux.stamp, sizeof(p->mux.stamp),
				       BCRYPT_USE_SYSTEM_PREFERRED_RNG)))
		return STATUS_UNSUCCESSFUL;
	// Keep the PTS positive: the helper round-trips it through CMTime.
	p->mux.stamp >>= 1;
	InitializeObjectAttributes(&attrs, &path, OBJ_KERNEL_HANDLE | OBJ_CASE_INSENSITIVE, NULL, NULL);
	status = ZwCreateFile(&p->file, GENERIC_READ | GENERIC_WRITE | SYNCHRONIZE, &attrs, &iosb,
			      NULL, 0, 0, FILE_OPEN, FILE_NON_DIRECTORY_FILE, NULL, 0);
	if (!NT_SUCCESS(status)) {
		p->file = NULL;
		return status;
	}
	status = ObReferenceObjectByHandle(p->file, SYNCHRONIZE, *IoFileObjectType, KernelMode,
					   (void **)&p->object, NULL);
	if (!NT_SUCCESS(status) || video_probe(&p->mux) != VIDEO_OK) {
		disconnect(p);
		return STATUS_DEVICE_NOT_READY;
	}
	return STATUS_SUCCESS;
}

static struct video_port *make_port(void)
{
	struct video_port *p = ExAllocatePool2(POOL_FLAG_NON_PAGED, sizeof(*p), VIDEO_TAG);
	if (!p) return NULL;
	p->io = ExAllocatePool2(POOL_FLAG_NON_PAGED, sizeof(*p->io), VIDEO_TAG);
	if (!p->io) {
		video_release(p);
		return NULL;
	}
	p->mux.io = p;
	p->mux.transfer = transfer;
	p->mux.receive = receive;
	p->mux.alloc = video_alloc;
	p->mux.release = video_release;
	return p;
}

static NTSTATUS perform(RUXNWDDM_ADAPTER *a, RUXNWDDM_DEVICE *dev, struct video_request *q,
			UCHAR *bytes, UINT n)
{
	struct video_port *p = a->video;
	enum video_result rc;
	NTSTATUS status;

	if (!a->video_online) return STATUS_DEVICE_NOT_READY;
	if (!p || !p->file) {
		if (n || (q->op != VIDEO_PROBE && q->op != VIDEO_OPEN)) return STATUS_INVALID_PARAMETER;
		if (!p) {
			a->video = p = make_port();
			if (!p) return STATUS_NO_MEMORY;
		}
		p->deadline = KeQueryInterruptTime() + 500 * VIDEO_MS;
		status = connect_port(p);
		if (!NT_SUCCESS(status)) return status;
	}
	p->deadline = KeQueryInterruptTime() + (q->op == VIDEO_PUT ? 5000 : 500) * VIDEO_MS;
	rc = video_call(&p->mux, dev, PsGetCurrentProcess(), q, bytes, n);
	if (rc == VIDEO_OK && q->op == VIDEO_OPEN) dev->video_used = TRUE;
	// A probe does not keep the exclusive port away from ruxnmft.
	if (rc == VIDEO_LOST || !video_active(&p->mux)) disconnect(p);
	switch (rc) {
	case VIDEO_OK: return STATUS_SUCCESS;
	case VIDEO_BUSY: return STATUS_DEVICE_BUSY;
	case VIDEO_REJECTED: return STATUS_DATA_ERROR;
	case VIDEO_LOST: return STATUS_DEVICE_NOT_READY;
	default: return STATUS_INVALID_PARAMETER;
	}
}

NTSTATUS ruxnwddm_video_escape(RUXNWDDM_ADAPTER *a, RUXNWDDM_DEVICE *dev,
			       struct ruxnwddm_escape_header *header, UINT size)
{
	struct video_request q;
	UINT base = sizeof(*header) + sizeof(q);
	LARGE_INTEGER timeout;
	NTSTATUS status;

	if (!dev || dev->adapter != a || size < base || size - base > VIDEO_CHUNK ||
	    KeGetCurrentIrql() != PASSIVE_LEVEL || KeAreAllApcsDisabled()) return STATUS_INVALID_PARAMETER;
	RtlCopyMemory(&q, header + 1, sizeof(q));
	if (q.op == VIDEO_OPEN && (!video_size(q.width, q.height) || q.codec < VDEC_CODEC_H264 ||
			      q.codec > VDEC_CODEC_AV1 || size != base)) return STATUS_INVALID_PARAMETER;
	timeout.QuadPart = -5000 * VIDEO_MS;
	if (KeWaitForSingleObject(&a->video_gate, Executive, KernelMode, FALSE, &timeout) != STATUS_SUCCESS)
		return STATUS_IO_TIMEOUT;
	status = perform(a, dev, &q, (UCHAR *)header + base, size - base);
	KeSetEvent(&a->video_gate, IO_NO_INCREMENT, FALSE);
	RtlCopyMemory(header + 1, &q, sizeof(q));
	return status;
}

// Dxgkrnl also destroys devices of a process killed during a frame.
void ruxnwddm_video_exit(RUXNWDDM_DEVICE *dev)
{
	RUXNWDDM_ADAPTER *a = dev->adapter;
	struct video_port *p;

	if (!dev->video_used) return;
	KeWaitForSingleObject(&a->video_gate, Executive, KernelMode, FALSE, NULL);
	p = a->video;
	if (p && p->file) {
		p->deadline = KeQueryInterruptTime() + 500 * VIDEO_MS;
		if (video_exit(&p->mux, dev) == VIDEO_LOST || !video_active(&p->mux)) disconnect(p);
	}
	KeSetEvent(&a->video_gate, IO_NO_INCREMENT, FALSE);
}

void ruxnwddm_video_stop(RUXNWDDM_ADAPTER *a, BOOLEAN removing)
{
	struct video_port *p;

	KeWaitForSingleObject(&a->video_gate, Executive, KernelMode, FALSE, NULL);
	a->video_online = FALSE;
	p = a->video;
	if (p) {
		p->deadline = KeQueryInterruptTime() + 500 * VIDEO_MS;
		if (p->file) {
			for (int i = 0; i < VIDEO_SESSIONS; i++) {
				struct video_session *s = &p->mux.sessions[i];
				if (s->device && video_drop(&p->mux, s) != VIDEO_OK) break;
			}
		}
		disconnect(p);
		if (removing) {
			// Give cancellation its own budget on removal. Never reuse
			// memory a broken lower driver could still complete into.
			p->deadline = KeQueryInterruptTime() + 500 * VIDEO_MS;
			if (!p->pending || completed(p)) video_release(p->io);
			if (p->object) ObDereferenceObject(p->object);
			video_release(p);
			a->video = NULL;
		}
	}
	KeSetEvent(&a->video_gate, IO_NO_INCREMENT, FALSE);
}
