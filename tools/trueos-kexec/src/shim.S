/*
 * Physical entry point used after Linux kexec_load transfers control.
 *
 * Linux enters this code with paging on, interrupts off, and the BSP on.
 * The launcher patches the four little-endian 64-bit markers below. All
 * symbols are local, so objcopy produces a position-independent flat image.
 */
    .intel_syntax noprefix
    .section .text
    .global trueos_kexec_entry
    .type trueos_kexec_entry, @function
trueos_kexec_entry:
    cli
    cld

    /* Mirror the native UEFI loader's final cache and PAT preparation. */
    mov r8, cr0
    mov rax, r8
    or rax, 0x40000000             /* CR0.CD */
    and rax, 0xffffffffdfffffff     /* CR0.NW = 0 */
    mov cr0, rax
    wbinvd

    mov ecx, 0x277                 /* IA32_PAT */
    mov eax, 0x00070406
    mov edx, 0x00000105
    wrmsr

    /* UEFI leaves these per-CPU MSRs zero. Kexec inherits Linux's values. */
    xor eax, eax
    xor edx, edx
    mov ecx, 0xc0000100            /* IA32_FS_BASE */
    wrmsr
    mov ecx, 0xc0000101            /* IA32_GS_BASE */
    wrmsr
    mov ecx, 0xc0000102            /* IA32_KERNEL_GS_BASE */
    wrmsr

    /* Permit NX mappings for the kernel and AP trampoline. */
    mov ecx, 0xc0000080            /* IA32_EFER */
    rdmsr
    or eax, 0x800
    wrmsr

    /* The next instruction remains reachable through the identity mapping. */
    movabs rax, 0x4b455845435f5233 /* marker: new CR3 physical address */
    mov cr3, rax

    mov rax, cr4
    and rax, 0xfffffffffffdff7f     /* clear PGE and PCIDE */
    mov cr4, rax

    movabs rax, 0x4b455845435f4744 /* marker: high-half GDTR address */
    lgdt [rax]

    movabs rsp, 0x4b455845435f5354 /* marker: high-half shim stack top */
    push 8                         /* kernel code selector */
    lea rax, [rip + 2f]
    push rax
    retfq
2:
    mov ax, 16                     /* kernel data selector */
    mov ds, ax
    mov es, ax
    mov ss, ax
    xor eax, eax
    mov fs, ax
    mov gs, ax
    mov ax, 24                     /* loader TSS selector */
    ltr ax

    mov rax, r8
    or rax, 0x10000                /* CR0.WP */
    mov cr0, rax

    xor eax, eax
    xor ebx, ebx
    xor ecx, ecx
    xor edx, edx
    xor esi, esi
    xor edi, edi
    xor ebp, ebp
    xor r8d, r8d
    xor r9d, r9d
    xor r10d, r10d
    xor r11d, r11d
    xor r12d, r12d
    xor r13d, r13d
    xor r14d, r14d
    xor r15d, r15d

    movabs rax, 0x4b455845435f454e /* marker: high-half TRUEOS entry */
    jmp rax
    .size trueos_kexec_entry, .-trueos_kexec_entry

    .section .note.GNU-stack,"",@progbits
