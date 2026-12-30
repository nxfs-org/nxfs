/* SPDX-License-Identifier: GPL-2.0-only */
/* Copyright (C) 2026 Vishal Bagade */
/*
 * The way back from a panic of the core.
 *
 * unsigned long nxfs_try_call(void (*f)(void *data), void *data, void **stack)
 *	Calls f(data) and returns 0. *stack is the stack pointer behind the
 *	saved registers.
 * void nxfs_try_escape(void *stack)
 *	Returns from that nxfs_try_call() once more, with 1. Only while it runs,
 *	and in the same task.
 */
#include <linux/linkage.h>
#include <asm/asm.h>
#include <asm/frame.h>
#include <asm/nospec-branch.h>
#include <asm/unwind_hints.h>

	.text

.macro nxfs_restore
	addq	$8, %rsp
	popq	%r15
	popq	%r14
	popq	%r13
	popq	%r12
	popq	%rbx
	popq	%rbp
.endm

SYM_FUNC_START(nxfs_try_call)
	pushq	%rbp
	movq	%rsp, %rbp
	pushq	%rbx
	pushq	%r12
	pushq	%r13
	pushq	%r14
	pushq	%r15
	subq	$8, %rsp
	movq	%rsp, (%rdx)
	movq	%rdi, %rax
	movq	%rsi, %rdi
	CALL_NOSPEC rax
	xorl	%eax, %eax
	nxfs_restore
	RET

SYM_INNER_LABEL(nxfs_try_escape, SYM_L_GLOBAL)
	/* A call from C, noreturn: its own return address is given up. */
	UNWIND_HINT_UNDEFINED
	ANNOTATE_NOENDBR
	/* First as in the caller: an unwinder may look at any moment. */
	movq	48(%rdi), %rbp
	movq	%rdi, %rsp
	UNWIND_HINT sp_reg=ORC_REG_SP sp_offset=64 type=UNWIND_HINT_TYPE_CALL
	movl	$1, %eax
	nxfs_restore
	UNWIND_HINT_FUNC
	RET
SYM_FUNC_END(nxfs_try_call)
_ASM_NOKPROBE(nxfs_try_call)
_ASM_NOKPROBE(nxfs_try_escape)
