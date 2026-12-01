//! Verifies the hand-written declarations against the SDK's
//! `infiniband/verbs.h`.
//!
//! A C probe listing every declared struct, field and constant is generated
//! from the tables below, compiled with `xcrun clang` against the SDK header
//! and run; its output (sizes, alignments, offsets, values) must match the
//! Rust side exactly. Skips with a message when the SDK lacks the header.

#![cfg(target_os = "macos")]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::mem::{self, MaybeUninit};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

use librdma_sys::*;

struct TypeLayout {
    c_name: &'static str,
    size: usize,
    align: usize,
    fields: Vec<FieldLayout>,
}

struct FieldLayout {
    c_path: &'static str,
    offset: usize,
    size: usize,
}

fn pointee_size<T>(_: *const T) -> usize {
    mem::size_of::<T>()
}

/// C member path: the Rust path, or the explicit `as "..."` override (for
/// fields that are anonymous unions in C).
macro_rules! c_path {
    ($f:ident $(. $g:ident)* ;) => { concat!(stringify!($f) $(, ".", stringify!($g))*) };
    ($f:ident $(. $g:ident)* ; $c:literal) => { $c };
}

macro_rules! layouts {
    ($( $kw:ident $ty:ident { $( $f:ident $(. $g:ident)* $(as $c:literal)? ),* $(,)? } )*) => {
        vec![$({
            let value = MaybeUninit::<$ty>::uninit();
            let base = value.as_ptr();
            TypeLayout {
                c_name: concat!(stringify!($kw), " ", stringify!($ty)),
                size: mem::size_of::<$ty>(),
                align: mem::align_of::<$ty>(),
                fields: vec![$({
                    // SAFETY: only computes a place address inside `value`;
                    // nothing is read.
                    let field = unsafe { &raw const (*base).$f $(.$g)* };
                    FieldLayout {
                        c_path: c_path!($f $(. $g)* ; $($c)?),
                        offset: field as usize - base as usize,
                        size: pointee_size(field),
                    }
                }),*],
            }
        }),*]
    };
}

#[allow(clippy::too_many_lines, reason = "one entry per declared struct")]
fn rust_layouts() -> Vec<TypeLayout> {
    layouts! {
        union ibv_gid { raw, global, global.subnet_prefix, global.interface_id }
        struct ibv_port_attr {
            state, max_mtu, active_mtu, gid_tbl_len, port_cap_flags, max_msg_sz,
            bad_pkey_cntr, qkey_viol_cntr, pkey_tbl_len, lid, sm_lid, lmc, max_vl_num,
            sm_sl, subnet_timeout, init_type_reply, active_width, active_speed,
            phys_state, link_layer, flags, port_cap_flags2,
        }
        struct ibv_wc {
            wr_id, status, opcode, vendor_err, byte_len,
            imm.imm_data as "imm_data", imm.invalidated_rkey as "invalidated_rkey",
            qp_num, src_qp, wc_flags, pkey_index, slid, sl, dlid_path_bits,
        }
        struct ibv_global_route { dgid, flow_label, sgid_index, hop_limit, traffic_class }
        struct ibv_ah_attr { grh, dlid, sl, src_path_bits, static_rate, is_global, port_num }
        struct ibv_qp_cap { max_send_wr, max_recv_wr, max_send_sge, max_recv_sge, max_inline_data }
        struct ibv_qp_init_attr { qp_context, send_cq, recv_cq, srq, cap, qp_type, sq_sig_all }
        struct ibv_qp_attr {
            qp_state, cur_qp_state, path_mtu, path_mig_state, qkey, rq_psn, sq_psn,
            dest_qp_num, qp_access_flags, cap, ah_attr, alt_ah_attr, pkey_index,
            alt_pkey_index, en_sqd_async_notify, sq_draining, max_rd_atomic,
            max_dest_rd_atomic, min_rnr_timer, port_num, timeout, retry_cnt, rnr_retry,
            alt_port_num, alt_timeout, rate_limit,
        }
        struct ibv_sge { addr, length, lkey }
        struct ibv_mw_bind_info { mr, addr, length, mw_access_flags }
        struct ibv_send_wr {
            wr_id, next, sg_list, num_sge, opcode, send_flags,
            imm.imm_data as "imm_data", imm.invalidate_rkey as "invalidate_rkey",
            wr, wr.rdma, wr.rdma.remote_addr, wr.rdma.rkey,
            wr.atomic, wr.atomic.remote_addr, wr.atomic.compare_add, wr.atomic.swap,
            wr.atomic.rkey, wr.ud, wr.ud.ah, wr.ud.remote_qpn, wr.ud.remote_qkey,
            qp_type, qp_type.xrc, qp_type.xrc.remote_srqn,
            ext.bind_mw as "bind_mw", ext.bind_mw.mw as "bind_mw.mw",
            ext.bind_mw.rkey as "bind_mw.rkey", ext.bind_mw.bind_info as "bind_mw.bind_info",
            ext.tso as "tso", ext.tso.hdr as "tso.hdr", ext.tso.hdr_sz as "tso.hdr_sz",
            ext.tso.mss as "tso.mss",
        }
        struct ibv_recv_wr { wr_id, next, sg_list, num_sge }
        struct _ibv_device_ops { _dummy1, _dummy2 }
        struct ibv_device { _ops, node_type, transport_type, name, dev_name, dev_path, ibdev_path }
        struct ibv_context_ops {
            _compat_query_device, _compat_query_port, _compat_alloc_pd, _compat_dealloc_pd,
            _compat_reg_mr, _compat_rereg_mr, _compat_dereg_mr, alloc_mw, bind_mw, dealloc_mw,
            _compat_create_cq, poll_cq, req_notify_cq, _compat_cq_event, _compat_resize_cq,
            _compat_destroy_cq, _compat_create_srq, _compat_modify_srq, _compat_query_srq,
            _compat_destroy_srq, post_srq_recv, _compat_create_qp, _compat_query_qp,
            _compat_modify_qp, _compat_destroy_qp, post_send, post_recv, _compat_create_ah,
            _compat_destroy_ah, _compat_attach_mcast, _compat_detach_mcast, _compat_async_event,
        }
        struct ibv_context { device, ops, cmd_fd, async_fd, num_comp_vectors, mutex, abi_compat }
        struct verbs_context {
            query_port, advise_mr, alloc_null_mr, read_counters, attach_counters_point_flow,
            create_counters, destroy_counters, reg_dm_mr, alloc_dm, free_dm,
            modify_flow_action_esp, destroy_flow_action, create_flow_action_esp,
            modify_qp_rate_limit, alloc_parent_domain, dealloc_td, alloc_td, modify_cq,
            post_srq_ops, destroy_rwq_ind_table, create_rwq_ind_table, destroy_wq, modify_wq,
            create_wq, query_rt_values, create_cq_ex, priv_ as "priv", query_device_ex,
            ibv_destroy_flow, ABI_placeholder2, ibv_create_flow, ABI_placeholder1, open_qp,
            create_qp_ex, get_srq_num, create_srq_ex, open_xrcd, close_xrcd,
            _ABI_placeholder3, sz, context,
        }
        struct ibv_pd { context, handle }
        struct ibv_mr { context, pd, addr, length, handle, lkey, rkey }
        struct ibv_comp_channel { context, fd, refcnt }
        struct ibv_cq {
            context, channel, cq_context, handle, cqe, mutex, cond,
            comp_events_completed, async_events_completed,
        }
        struct ibv_qp {
            context, qp_context, pd, send_cq, recv_cq, srq, handle, qp_num, state, qp_type,
            mutex, cond, events_completed,
        }
    }
}

macro_rules! constants {
    ($($name:ident),* $(,)?) => {
        vec![$((stringify!($name), i64::from($name))),*]
    };
}

#[allow(clippy::too_many_lines, reason = "one entry per declared constant")]
fn rust_constants() -> Vec<(&'static str, i64)> {
    constants![
        IBV_NODE_UNKNOWN,
        IBV_NODE_CA,
        IBV_NODE_SWITCH,
        IBV_NODE_ROUTER,
        IBV_NODE_RNIC,
        IBV_NODE_USNIC,
        IBV_NODE_USNIC_UDP,
        IBV_NODE_UNSPECIFIED,
        IBV_NODE_THUNDERBOLT,
        IBV_TRANSPORT_UNKNOWN,
        IBV_TRANSPORT_IB,
        IBV_TRANSPORT_IWARP,
        IBV_TRANSPORT_USNIC,
        IBV_TRANSPORT_USNIC_UDP,
        IBV_TRANSPORT_UNSPECIFIED,
        IBV_TRANSPORT_THUNDERBOLT,
        IBV_MTU_256,
        IBV_MTU_512,
        IBV_MTU_1024,
        IBV_MTU_2048,
        IBV_MTU_4096,
        IBV_PORT_NOP,
        IBV_PORT_DOWN,
        IBV_PORT_INIT,
        IBV_PORT_ARMED,
        IBV_PORT_ACTIVE,
        IBV_PORT_ACTIVE_DEFER,
        IBV_LINK_LAYER_UNSPECIFIED,
        IBV_LINK_LAYER_INFINIBAND,
        IBV_LINK_LAYER_ETHERNET,
        IBV_LINK_LAYER_THUNDERBOLT,
        IBV_WC_SUCCESS,
        IBV_WC_LOC_LEN_ERR,
        IBV_WC_LOC_QP_OP_ERR,
        IBV_WC_LOC_EEC_OP_ERR,
        IBV_WC_LOC_PROT_ERR,
        IBV_WC_WR_FLUSH_ERR,
        IBV_WC_MW_BIND_ERR,
        IBV_WC_BAD_RESP_ERR,
        IBV_WC_LOC_ACCESS_ERR,
        IBV_WC_REM_INV_REQ_ERR,
        IBV_WC_REM_ACCESS_ERR,
        IBV_WC_REM_OP_ERR,
        IBV_WC_RETRY_EXC_ERR,
        IBV_WC_RNR_RETRY_EXC_ERR,
        IBV_WC_LOC_RDD_VIOL_ERR,
        IBV_WC_REM_INV_RD_REQ_ERR,
        IBV_WC_REM_ABORT_ERR,
        IBV_WC_INV_EECN_ERR,
        IBV_WC_INV_EEC_STATE_ERR,
        IBV_WC_FATAL_ERR,
        IBV_WC_RESP_TIMEOUT_ERR,
        IBV_WC_GENERAL_ERR,
        IBV_WC_TM_ERR,
        IBV_WC_TM_RNDV_INCOMPLETE,
        IBV_WC_SEND,
        IBV_WC_RDMA_WRITE,
        IBV_WC_RDMA_READ,
        IBV_WC_COMP_SWAP,
        IBV_WC_FETCH_ADD,
        IBV_WC_BIND_MW,
        IBV_WC_LOCAL_INV,
        IBV_WC_TSO,
        IBV_WC_FLUSH,
        IBV_WC_ATOMIC_WRITE,
        IBV_WC_RECV,
        IBV_WC_RECV_RDMA_WITH_IMM,
        IBV_WC_GRH,
        IBV_WC_WITH_IMM,
        IBV_WC_IP_CSUM_OK,
        IBV_WC_WITH_INV,
        IBV_ACCESS_LOCAL_WRITE,
        IBV_ACCESS_REMOTE_WRITE,
        IBV_ACCESS_REMOTE_READ,
        IBV_ACCESS_REMOTE_ATOMIC,
        IBV_ACCESS_MW_BIND,
        IBV_ACCESS_ZERO_BASED,
        IBV_ACCESS_ON_DEMAND,
        IBV_ACCESS_HUGETLB,
        IBV_QPT_RC,
        IBV_QPT_UC,
        IBV_QPT_UD,
        IBV_QP_STATE,
        IBV_QP_CUR_STATE,
        IBV_QP_EN_SQD_ASYNC_NOTIFY,
        IBV_QP_ACCESS_FLAGS,
        IBV_QP_PKEY_INDEX,
        IBV_QP_PORT,
        IBV_QP_QKEY,
        IBV_QP_AV,
        IBV_QP_PATH_MTU,
        IBV_QP_TIMEOUT,
        IBV_QP_RETRY_CNT,
        IBV_QP_RNR_RETRY,
        IBV_QP_RQ_PSN,
        IBV_QP_MAX_QP_RD_ATOMIC,
        IBV_QP_ALT_PATH,
        IBV_QP_MIN_RNR_TIMER,
        IBV_QP_SQ_PSN,
        IBV_QP_MAX_DEST_RD_ATOMIC,
        IBV_QP_PATH_MIG_STATE,
        IBV_QP_CAP,
        IBV_QP_DEST_QPN,
        IBV_QP_RATE_LIMIT,
        IBV_QPS_RESET,
        IBV_QPS_INIT,
        IBV_QPS_RTR,
        IBV_QPS_RTS,
        IBV_QPS_SQD,
        IBV_QPS_SQE,
        IBV_QPS_ERR,
        IBV_QPS_UNKNOWN,
        IBV_MIG_MIGRATED,
        IBV_MIG_REARM,
        IBV_MIG_ARMED,
        IBV_WR_RDMA_WRITE,
        IBV_WR_RDMA_WRITE_WITH_IMM,
        IBV_WR_SEND,
        IBV_WR_SEND_WITH_IMM,
        IBV_WR_RDMA_READ,
        IBV_WR_ATOMIC_CMP_AND_SWP,
        IBV_WR_ATOMIC_FETCH_AND_ADD,
        IBV_WR_LOCAL_INV,
        IBV_WR_BIND_MW,
        IBV_WR_SEND_WITH_INV,
        IBV_WR_TSO,
        IBV_SEND_FENCE,
        IBV_SEND_SIGNALED,
        IBV_SEND_SOLICITED,
        IBV_SEND_INLINE,
        IBV_SEND_IP_CSUM,
    ]
}

/// Emits one output line per measurement, keyed like the Rust side.
fn c_probe(layouts: &[TypeLayout], constants: &[(&str, i64)]) -> String {
    let mut c = String::from(
        "#include <stddef.h>\n#include <stdio.h>\n#include <infiniband/verbs.h>\n\
         int main(void) {\n",
    );
    for t in layouts {
        let ty = t.c_name;
        writeln!(
            c,
            r#"  printf("{ty} size %zu\n{ty} align %zu\n", sizeof({ty}), _Alignof({ty}));"#
        )
        .unwrap();
        for f in &t.fields {
            let path = f.c_path;
            writeln!(
                c,
                r#"  printf("{ty}.{path} offset %zu\n{ty}.{path} size %zu\n", offsetof({ty}, {path}), sizeof((({ty} *)0)->{path}));"#
            )
            .unwrap();
        }
    }
    for (name, _) in constants {
        writeln!(
            c,
            r#"  printf("{name} value %lld\n", (long long)({name}));"#
        )
        .unwrap();
    }
    c.push_str("  return 0;\n}\n");
    c
}

fn rust_measurements(layouts: &[TypeLayout], constants: &[(&str, i64)]) -> BTreeMap<String, i64> {
    let mut m = BTreeMap::new();
    let n = |v: usize| i64::try_from(v).unwrap();
    for t in layouts {
        m.insert(format!("{} size", t.c_name), n(t.size));
        m.insert(format!("{} align", t.c_name), n(t.align));
        for f in &t.fields {
            m.insert(format!("{}.{} offset", t.c_name, f.c_path), n(f.offset));
            m.insert(format!("{}.{} size", t.c_name, f.c_path), n(f.size));
        }
    }
    for &(name, value) in constants {
        m.insert(format!("{name} value"), value);
    }
    m
}

fn parse_measurements(output: &str) -> BTreeMap<String, i64> {
    output
        .lines()
        .map(|line| {
            let (key, value) = line.rsplit_once(' ').expect("malformed probe output");
            (
                key.to_owned(),
                value.parse().expect("non-integer probe value"),
            )
        })
        .collect()
}

/// Returns the SDK root if it ships `infiniband/verbs.h`.
fn sdk_with_verbs_header() -> Result<PathBuf, String> {
    let output = Command::new("xcrun")
        .args(["--sdk", "macosx", "--show-sdk-path"])
        .output()
        .map_err(|e| format!("cannot run xcrun: {e}"))?;
    if !output.status.success() {
        return Err("xcrun could not locate the macOS SDK".into());
    }
    let sdk = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    if sdk.join("usr/include/infiniband/verbs.h").is_file() {
        Ok(sdk)
    } else {
        Err(format!(
            "{} has no usr/include/infiniband/verbs.h (needs the macOS 26.2+ SDK)",
            sdk.display()
        ))
    }
}

/// Compiles the probe; on failure returns clang's diagnostics.
#[allow(
    clippy::unwrap_in_result,
    reason = "I/O failures here are test failures; only compile errors are returned"
)]
fn compile(sdk: &Path, source: &str) -> Result<PathBuf, String> {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("librdma-sys-layout");
    fs::create_dir_all(&dir).unwrap();
    let src = dir.join("probe.c");
    let exe = dir.join("probe");
    fs::write(&src, source).unwrap();

    let output = Command::new("xcrun")
        .args([
            "--sdk",
            "macosx",
            "clang",
            "-std=c11",
            "-Wall",
            "-Werror",
            "-isysroot",
        ])
        .arg(sdk)
        .arg("-o")
        .arg(&exe)
        .arg(&src)
        .output()
        .expect("failed to run clang");
    if output.status.success() {
        Ok(exe)
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

fn run(exe: &Path) -> String {
    let output = Command::new(exe).output().expect("failed to run probe");
    assert!(
        output.status.success(),
        "probe exited with {}",
        output.status
    );
    String::from_utf8(output.stdout).unwrap()
}

/// The identifiers clang reports as undeclared.
fn undeclared_identifiers(diagnostics: &str) -> Vec<&str> {
    const MARKER: &str = "use of undeclared identifier '";
    diagnostics
        .match_indices(MARKER)
        .filter_map(|(at, _)| {
            let rest = &diagnostics[at + MARKER.len()..];
            rest.split_once('\'').map(|(name, _)| name)
        })
        .collect()
}

#[test]
fn layouts_match_sdk_header() {
    let sdk = match sdk_with_verbs_header() {
        Ok(sdk) => sdk,
        Err(reason) => {
            eprintln!("SKIPPED layouts_match_sdk_header: {reason}");
            return;
        }
    };
    if env::var_os("LIBRDMA_SYS_LAYOUT_VERBOSE").is_some() {
        eprintln!("checking layouts against {}", sdk.display());
    }

    let layouts = rust_layouts();
    let mut constants = rust_constants();
    let exe = match compile(&sdk, &c_probe(&layouts, &constants)) {
        Ok(exe) => exe,
        Err(diagnostics) => {
            // Older SDKs lack some of Apple's later additions to the header
            // (e.g. the Thunderbolt node and transport types). Skip exactly
            // those constants; any other error fails the test.
            let missing = undeclared_identifiers(&diagnostics);
            let known = |name: &str| constants.iter().any(|&(constant, _)| constant == name);
            assert!(
                !missing.is_empty() && missing.iter().all(|name| known(name)),
                "probe failed to compile against {}:\n{diagnostics}",
                sdk.display()
            );
            eprintln!(
                "NOTE layouts_match_sdk_header: {} does not declare {missing:?}; not checking them",
                sdk.display()
            );
            constants.retain(|(name, _)| !missing.contains(name));
            compile(&sdk, &c_probe(&layouts, &constants)).unwrap_or_else(|diagnostics| {
                panic!(
                    "probe failed to compile against {}:\n{diagnostics}",
                    sdk.display()
                )
            })
        }
    };
    let expected = parse_measurements(&run(&exe));
    let actual = rust_measurements(&layouts, &constants);

    assert_eq!(
        expected.len(),
        actual.len(),
        "probe and Rust tables differ in length"
    );
    let mismatches: Vec<String> = expected
        .iter()
        .filter(|&(key, c)| actual.get(key) != Some(c))
        .map(|(key, c)| format!("{key}: C = {c}, Rust = {:?}", actual.get(key)))
        .collect();
    assert!(
        mismatches.is_empty(),
        "{} layout mismatch(es) against {}:\n{}",
        mismatches.len(),
        sdk.display(),
        mismatches.join("\n")
    );
}
