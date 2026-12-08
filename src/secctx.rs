/* SPDX-License-Identifier: GPL-3.0-or-later */
/*! Security context setup communication with the Wayland compositor */
use crate::tag;
use crate::util::*;
use crate::wayland::*;
use crate::wayland_gen::*;
use log::debug;
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags};
use nix::sys::signal;
use nix::sys::socket;
use nix::unistd;
use std::io::{Cursor, IoSlice, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};

/** Given nonblocking `fd`, read exactly enough to fill `data`, or return error.
 * This blocks until completion or error. Returns Err(None) on EOF, or Err(EINTR)
 * if interrupted by a signal that sets `signal_received`. */
fn read_exact_or_signal(
    fd: &OwnedFd,
    data: &mut [u8],
    pollmask: signal::SigSet,
    signal_received: &AtomicBool,
) -> Result<(), Option<nix::Error>> {
    let mut offset = 0;
    while offset < data.len() {
        let mut pfds = [PollFd::new(fd.as_fd(), PollFlags::POLLIN)];
        let res = nix::poll::ppoll(&mut pfds, None, Some(pollmask));
        if signal_received.load(Ordering::Relaxed) {
            debug!("Received SIGINT or SIGTERM");
            return Err(Some(Errno::EINTR));
        }

        if let Err(errno) = res {
            assert!(errno == Errno::EINTR || errno == Errno::EAGAIN);
            continue;
        }

        let rev = pfds[0].revents().unwrap();
        if rev.contains(PollFlags::POLLERR) {
            return Err(Some(Errno::EIO));
        }
        if !rev.contains(PollFlags::POLLIN) {
            continue;
        }

        match unistd::read(fd, &mut data[offset..]) {
            Ok(s) => {
                if s == 0 {
                    return Err(None);
                }
                offset += s;
            }
            Err(Errno::EINTR) | Err(Errno::EAGAIN) => {
                continue;
            }
            Err(code) => {
                return Err(Some(code));
            }
        }
    }
    Ok(())
}

/** Given nonblocking `fd`, send the requested (short) message or return error.
 *
 * The message must be short enough that the kernel will certainly fit it into
 * its buffer. This blocks until completion or error. Returns Err(EINTR)
 * if interrupted by a signal that sets `signal_received`. */
fn sendmsg_or_signal(
    fd: &OwnedFd,
    data: &[u8],
    fds: &[RawFd],
    pollmask: signal::SigSet,
    signal_received: &AtomicBool,
) -> Result<(), nix::Error> {
    let iovs = [IoSlice::new(data)];
    let cmsgs = [nix::sys::socket::ControlMessage::ScmRights(fds)];

    loop {
        let mut pfds = [PollFd::new(fd.as_fd(), PollFlags::POLLOUT)];
        let res = nix::poll::ppoll(&mut pfds, None, Some(pollmask));
        if signal_received.load(Ordering::Relaxed) {
            debug!("Received SIGINT or SIGTERM");
            return Err(Errno::EINTR);
        }

        if let Err(errno) = res {
            assert!(errno == Errno::EINTR || errno == Errno::EAGAIN);
            continue;
        }

        let rev = pfds[0].revents().unwrap();
        if rev.contains(PollFlags::POLLERR) {
            return Err(Errno::EIO);
        }
        if rev.contains(PollFlags::POLLHUP) {
            return Err(Errno::EPIPE);
        }

        if !rev.contains(PollFlags::POLLOUT) {
            continue;
        }

        match socket::sendmsg::<()>(
            fd.as_raw_fd(),
            &iovs,
            if fds.is_empty() { &[] } else { &cmsgs },
            nix::sys::socket::MsgFlags::empty(),
            None,
        ) {
            Ok(s) => {
                assert!(s == data.len());
                return Ok(());
            }
            Err(Errno::EINTR) | Err(Errno::EAGAIN) => {
                continue;
            }
            Err(x) => {
                return Err(x);
            }
        }
    }
}

fn read_event(
    connection: &OwnedFd,
    pollmask: signal::SigSet,
    signal_received: &AtomicBool,
) -> Result<Vec<u8>, String> {
    let mut msg = vec![0; 8];
    read_exact_or_signal(connection, &mut msg, pollmask, signal_received)
        .map_err(|x| tag!("Reading from compositor failed: {:?}", x))?;

    let (_object_id, length, _opcode) = parse_wl_header(&msg);
    msg.resize(length, 0);

    read_exact_or_signal(connection, &mut msg[8..], pollmask, signal_received)
        .map_err(|x| tag!("Reading from compositor failed: {:?}", x))?;
    Ok(msg)
}

/**
 * Set up a security context.
 *
 * `connection` is a nonblocking socket connecting to the compositor.
 */
pub fn provide_secctx(
    connection: OwnedFd,
    app_id: &str,
    listen_fd: OwnedFd,
    close_fd: OwnedFd,
    pollmask: signal::SigSet,
    signal_received: &AtomicBool,
) -> Result<(), String> {
    let mut tmp = [0_u8; 64];
    let tmp_len = tmp.len();
    let mut dst = &mut tmp[..];
    let (display, registry, callback, manager, context, callback2) =
        (ObjId(1), ObjId(2), ObjId(3), ObjId(4), ObjId(5), ObjId(6));

    write_req_wl_display_get_registry(&mut dst, display, registry);
    write_req_wl_display_sync(&mut dst, display, callback);
    let msg_len = tmp_len - dst.len();

    debug!("Requesting compositor globals");
    sendmsg_or_signal(&connection, &tmp[..msg_len], &[], pollmask, signal_received)
        .map_err(|x| tag!("Failed to write to compositor: {:?}", x))?;

    let secctx_name: u32 = loop {
        let msg = read_event(&connection, pollmask, signal_received)?;
        let (object_id, _length, opcode) = parse_wl_header(&msg);

        if object_id == callback {
            /* wl_callback; only event is 'done' */
            return Err(tag!(
                "Compositor did not provide wp_security_context_manager_v1 global"
            ));
        } else if object_id == registry {
            if opcode != OPCODE_WL_REGISTRY_GLOBAL.code() {
                // global remove should not happen in first roundtrip for reasonable compositors
                debug!("Unexpected event from registry {}: {}", object_id, opcode);
                continue;
            }
            let (name, interface, version) = parse_evt_wl_registry_global(&msg[..])?;
            if interface != WP_SECURITY_CONTEXT_MANAGER_V1 {
                continue;
            }
            assert!(version >= 1);
            break name;
        } else {
            debug!("Unexpected event from object {}: {}", object_id, opcode);
        }
    };

    let mut tmp = [0_u8; 512];
    let tmp_len = tmp.len();
    let mut dst = &mut tmp[..];
    write_req_wl_registry_bind(
        &mut dst,
        registry,
        secctx_name,
        WP_SECURITY_CONTEXT_MANAGER_V1,
        1,
        manager,
    );
    write_req_wp_security_context_manager_v1_create_listener(&mut dst, manager, false, context);
    write_req_wp_security_context_v1_set_app_id(&mut dst, context, app_id.as_bytes());
    /* Set the instance id to indicate the root process */
    let pid = std::process::id();
    let mut pid_str = [0u8; 10];
    let mut pid_cursor = Cursor::new(&mut pid_str[..]);
    write!(pid_cursor, "{}", pid).unwrap();
    let pid_len = pid_cursor.position() as usize;
    write_req_wp_security_context_v1_set_instance_id(&mut dst, context, &pid_str[..pid_len]);
    write_req_wp_security_context_v1_set_sandbox_engine(&mut dst, context, "waypipe".as_bytes());
    write_req_wp_security_context_v1_commit(&mut dst, context);
    write_req_wl_display_sync(&mut dst, display, callback2);

    let msg_len = tmp_len - dst.len();
    let fds = [listen_fd.as_raw_fd(), close_fd.as_raw_fd()];
    debug!(
        "Setting security context with app_id: {}, instance id {}",
        app_id,
        std::str::from_utf8(&pid_str[..pid_len]).unwrap()
    );
    sendmsg_or_signal(
        &connection,
        &tmp[..msg_len],
        &fds,
        pollmask,
        signal_received,
    )
    .map_err(|x| tag!("Failed to write to compositor: {:?}", x))?;
    drop(close_fd);
    drop(listen_fd);

    /* Wait for callback2 to return. Technically this should not be necessary, since
     * in the event of failure later connections will break; but even libwayland 1.23
     * has the misbehavior of dropping trailing messages when the connection closes,
     * so a roundtrip is necessary to verify arrival. */
    loop {
        let msg = read_event(&connection, pollmask, signal_received)?;
        let (object_id, _length, opcode) = parse_wl_header(&msg);
        let opcode = MethodId::Event(opcode);

        if object_id == display {
            if opcode == OPCODE_WL_DISPLAY_DELETE_ID {
                continue;
            } else if opcode == OPCODE_WL_DISPLAY_ERROR {
                let (objid, code, errmsg) = parse_evt_wl_display_error(&msg)?;
                return Err(tag!(
                    "Failed to set security context: Wayland error on {}, {}: {}",
                    objid,
                    code,
                    EscapeAsciiPrintable(errmsg)
                ));
            } else {
                debug!("Unexpected event from object {}: {}", object_id, opcode);
            }
        } else if object_id == callback2 {
            if opcode == OPCODE_WL_CALLBACK_DONE {
                break;
            } else {
                debug!("Unexpected event from object {}: {}", object_id, opcode);
            }
        } else if object_id == registry || object_id == callback {
            // ignore
            continue;
        } else {
            debug!("Unexpected event from object {}: {}", object_id, opcode);
        }
    }

    /* Connection is safe to drop: compositor will keep listening until close_fd is hung up on */
    drop(connection);

    Ok(())
}
