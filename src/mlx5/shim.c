// The only C in bf2-storage: a thin layer over rdma-core (libibverbs + libmlx5).
//
// Why it exists: ibv_post_send, ibv_post_recv and ibv_poll_cq are static inline
// functions in <infiniband/verbs.h> -- there is no symbol to call from Rust --
// and the verbs structs they take have layouts we would otherwise have to
// mirror by hand. Compiled against the real headers, this file keeps every
// verbs struct on the C side; Rust sees opaque pointers and plain integers.
//
// Every function returns NULL / -1 on failure with errno set, like the calls
// it wraps.

#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <string.h>
#include <infiniband/verbs.h>
#include <infiniband/mlx5dv.h>

// --- device ------------------------------------------------------------------

struct ibv_context *bf2s_open(const char *name)
{
	int n = 0;
	struct ibv_device **list = ibv_get_device_list(&n);
	struct ibv_context *ctx = NULL;
	if (!list)
		return NULL;
	errno = ENODEV;
	for (int i = 0; i < n; i++) {
		if (strcmp(ibv_get_device_name(list[i]), name) == 0) {
			struct mlx5dv_context_attr attr = { .flags = MLX5DV_CONTEXT_FLAGS_DEVX };
			ctx = mlx5dv_open_device(list[i], &attr);
			break;
		}
	}
	ibv_free_device_list(list);
	return ctx;
}

int bf2s_close(struct ibv_context *ctx) { return ibv_close_device(ctx); }

// --- DEVX: firmware commands and objects ---------------------------------------

int bf2s_general_cmd(struct ibv_context *ctx, const void *in, size_t inlen, void *out, size_t outlen)
{
	return mlx5dv_devx_general_cmd(ctx, in, inlen, out, outlen);
}

struct mlx5dv_devx_obj *bf2s_obj_create(struct ibv_context *ctx, const void *in, size_t inlen,
					void *out, size_t outlen)
{
	return mlx5dv_devx_obj_create(ctx, in, inlen, out, outlen);
}

int bf2s_obj_modify(struct mlx5dv_devx_obj *obj, const void *in, size_t inlen, void *out, size_t outlen)
{
	return mlx5dv_devx_obj_modify(obj, in, inlen, out, outlen);
}

int bf2s_obj_query(struct mlx5dv_devx_obj *obj, const void *in, size_t inlen, void *out, size_t outlen)
{
	return mlx5dv_devx_obj_query(obj, in, inlen, out, outlen);
}

int bf2s_obj_destroy(struct mlx5dv_devx_obj *obj) { return mlx5dv_devx_obj_destroy(obj); }

// --- DEVX event channel ----------------------------------------------------------

struct mlx5dv_devx_event_channel *bf2s_evch_create(struct ibv_context *ctx)
{
	struct mlx5dv_devx_event_channel *ch = mlx5dv_devx_create_event_channel(ctx, 0);
	if (ch)
		fcntl(ch->fd, F_SETFL, fcntl(ch->fd, F_GETFL) | O_NONBLOCK);
	return ch;
}

int bf2s_evch_fd(struct mlx5dv_devx_event_channel *ch) { return ch->fd; }

int bf2s_evch_subscribe(struct mlx5dv_devx_event_channel *ch, struct mlx5dv_devx_obj *obj,
			uint16_t event, uint64_t cookie)
{
	uint16_t events[1] = { event };
	return mlx5dv_devx_subscribe_devx_event(ch, obj, sizeof(events), events, cookie);
}

// Read one pending event. Returns 1 and its cookie, 0 if none is pending, -1 on error.
int bf2s_evch_read(struct mlx5dv_devx_event_channel *ch, uint64_t *cookie)
{
	union {
		struct mlx5dv_devx_async_event_hdr hdr;
		uint8_t raw[512];
	} ev;
	ssize_t n = mlx5dv_devx_get_event(ch, &ev.hdr, sizeof(ev));
	if (n < 0)
		return (errno == EAGAIN || errno == EWOULDBLOCK) ? 0 : -1;
	*cookie = ev.hdr.cookie;
	return 1;
}

void bf2s_evch_destroy(struct mlx5dv_devx_event_channel *ch) { mlx5dv_devx_destroy_event_channel(ch); }

// --- protection domain, memory registration --------------------------------------

struct ibv_pd *bf2s_pd_alloc(struct ibv_context *ctx) { return ibv_alloc_pd(ctx); }
int bf2s_pd_free(struct ibv_pd *pd) { return ibv_dealloc_pd(pd); }

// The PD's firmware number, needed when a firmware command names the PD.
int bf2s_pd_num(struct ibv_pd *pd, uint32_t *pdn)
{
	struct mlx5dv_pd dv = { 0 };
	struct mlx5dv_obj obj = { .pd = { .in = pd, .out = &dv } };
	int r = mlx5dv_init_obj(&obj, MLX5DV_OBJ_PD);
	if (r == 0)
		*pdn = dv.pdn;
	return r;
}

struct ibv_mr *bf2s_mr_reg(struct ibv_pd *pd, void *addr, size_t len)
{
	return ibv_reg_mr(pd, addr, len, IBV_ACCESS_LOCAL_WRITE);
}

uint32_t bf2s_mr_lkey(struct ibv_mr *mr) { return mr->lkey; }
int bf2s_mr_dereg(struct ibv_mr *mr) { return ibv_dereg_mr(mr); }

// --- completion queues and their notification channel ------------------------------

struct ibv_comp_channel *bf2s_cc_create(struct ibv_context *ctx)
{
	struct ibv_comp_channel *cc = ibv_create_comp_channel(ctx);
	if (cc)
		fcntl(cc->fd, F_SETFL, fcntl(cc->fd, F_GETFL) | O_NONBLOCK);
	return cc;
}

int bf2s_cc_fd(struct ibv_comp_channel *cc) { return cc->fd; }
int bf2s_cc_destroy(struct ibv_comp_channel *cc) { return ibv_destroy_comp_channel(cc); }

// Consume one pending CQ notification and acknowledge it. Returns 1 if there was
// one, 0 if none was pending, -1 on error.
int bf2s_cc_take(struct ibv_comp_channel *cc)
{
	struct ibv_cq *cq;
	void *cq_ctx;
	if (ibv_get_cq_event(cc, &cq, &cq_ctx))
		return (errno == EAGAIN || errno == EWOULDBLOCK) ? 0 : -1;
	ibv_ack_cq_events(cq, 1);
	return 1;
}

struct ibv_cq *bf2s_cq_create(struct ibv_context *ctx, int cqe, struct ibv_comp_channel *cc)
{
	return ibv_create_cq(ctx, cqe, NULL, cc, 0);
}

int bf2s_cq_destroy(struct ibv_cq *cq) { return ibv_destroy_cq(cq); }
int bf2s_cq_arm(struct ibv_cq *cq) { return ibv_req_notify_cq(cq, 0); }

struct bf2s_wc {
	uint64_t wr_id;
	uint32_t status;   // enum ibv_wc_status; 0 = success
	uint32_t opcode;   // enum ibv_wc_opcode
	uint32_t byte_len;
	uint32_t vendor_err;
};

// Poll up to n completions into wc. Returns how many, or -1.
int bf2s_cq_poll(struct ibv_cq *cq, struct bf2s_wc *wc, int n)
{
	struct ibv_wc raw[16];
	if (n > 16)
		n = 16;
	int got = ibv_poll_cq(cq, n, raw);
	for (int i = 0; i < got; i++) {
		wc[i].wr_id = raw[i].wr_id;
		wc[i].status = raw[i].status;
		wc[i].opcode = raw[i].opcode;
		wc[i].byte_len = raw[i].byte_len;
		wc[i].vendor_err = raw[i].vendor_err;
	}
	return got;
}

// --- queue pairs -------------------------------------------------------------------

struct ibv_qp *bf2s_qp_create(struct ibv_pd *pd, struct ibv_cq *send_cq, struct ibv_cq *recv_cq,
			      uint32_t max_send_wr, uint32_t max_recv_wr, uint32_t max_send_sge,
			      uint32_t max_inline)
{
	struct ibv_qp_init_attr attr = {
		.send_cq = send_cq,
		.recv_cq = recv_cq,
		.cap = {
			.max_send_wr = max_send_wr,
			.max_recv_wr = max_recv_wr,
			.max_send_sge = max_send_sge,
			.max_recv_sge = 1,
			.max_inline_data = max_inline,
		},
		.qp_type = IBV_QPT_RC,
		.sq_sig_all = 1,
	};
	return ibv_create_qp(pd, &attr);
}

uint32_t bf2s_qp_num(struct ibv_qp *qp) { return qp->qp_num; }
int bf2s_qp_destroy(struct ibv_qp *qp) { return ibv_destroy_qp(qp); }

// Raw firmware QP state transition (RST2INIT, INIT2RTR, RTR2RTS) on a verbs QP.
int bf2s_qp_modify(struct ibv_qp *qp, const void *in, size_t inlen, void *out, size_t outlen)
{
	return mlx5dv_devx_qp_modify(qp, in, inlen, out, outlen);
}

static int fail_with(int r) { if (r) errno = r; return r ? -1 : 0; }

int bf2s_post_recv(struct ibv_qp *qp, uint64_t wr_id, uint64_t addr, uint32_t len, uint32_t lkey)
{
	struct ibv_sge sge = { .addr = addr, .length = len, .lkey = lkey };
	struct ibv_recv_wr wr = { .wr_id = wr_id, .sg_list = &sge, .num_sge = 1 }, *bad;
	return fail_with(ibv_post_recv(qp, &wr, &bad));
}

// One RDMA READ (write == 0) or WRITE between local memory and host memory.
int bf2s_post_rdma(struct ibv_qp *qp, uint64_t wr_id, int write, uint64_t laddr, uint32_t len,
		   uint32_t lkey, uint64_t raddr, uint32_t rkey)
{
	struct ibv_sge sge = { .addr = laddr, .length = len, .lkey = lkey };
	struct ibv_send_wr wr = {
		.wr_id = wr_id,
		.sg_list = &sge,
		.num_sge = 1,
		.opcode = write ? IBV_WR_RDMA_WRITE : IBV_WR_RDMA_READ,
		.wr.rdma = { .remote_addr = raddr, .rkey = rkey },
	}, *bad;
	return fail_with(ibv_post_send(qp, &wr, &bad));
}

// A small SEND with the payload inlined in the work request (an NVMe CQE).
int bf2s_post_send_inline(struct ibv_qp *qp, uint64_t wr_id, const void *data, uint32_t len)
{
	struct ibv_sge sge = { .addr = (uintptr_t)data, .length = len, .lkey = 0 };
	struct ibv_send_wr wr = {
		.wr_id = wr_id,
		.sg_list = &sge,
		.num_sge = 1,
		.opcode = IBV_WR_SEND,
		.send_flags = IBV_SEND_INLINE,
	}, *bad;
	return fail_with(ibv_post_send(qp, &wr, &bad));
}
