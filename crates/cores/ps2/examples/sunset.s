# Original bare-metal EE probe. Extract .text as a flat binary with llvm-objcopy.
# It starts with an ELF32 header so no PS2 linker or SDK is required.
.set noreorder
.text
base:
.ascii "\177ELF"
.byte 1,1,1
.space 9
.short 2,8                         # ET_EXEC, EM_MIPS
.long 1,0x00100100,52,0,0x20920001 # version, entry, phoff, shoff, R5900
.short 52,32,1,0,0,0
.long 1,0,0x00100000,0x00100000    # PT_LOAD
.long end-base,end-base,5,0x1000

.org 0x100
# Configure DISPLAY1 explicitly when inheriting a BIOS display mode.
lui   $12,0x1200
lui   $13,0x000e
ori   $13,$13,0xf13f               # DH=239, DW=319
dsll32 $13,$13,0
sd    $13,0x80($12)
lui   $8,0x10
ori   $8,$8,0x150
lui   $9,0x1000
ori   $9,$9,0x6000
lui   $10,0x10
ori   $10,$10,(end-base)
send:
.word 0x790b0000                   # LQ $11,0($8)
addiu $8,$8,16
.word 0x7d2b0000                   # SQ $11,0($9) -> GIF FIFO
bne   $8,$10,send
nop
break 0

.org 0x150
.include "sunset-packet.inc"
