# Original EE reset diagnostic, no vendor firmware. Load at 0xbfc00000.
.set noreorder
.set noat
.text
mfc0 $8,$15
srl $8,$8,8
addiu $9,$0,0x2e
bne $8,$9,fail
nop

# Write the memory-controller command and read the two device IDs.
lui $16,0xb000
ori $16,$16,0xf000
lui $9,0x21
sw $9,0x430($16)
lw $8,0x440($16)
lw $10,0x440($16)
bne $8,$10,fail
addiu $9,$0,0x1f
bne $8,$9,fail
lw $8,0x440($16)
bne $8,$0,fail
nop

# Copy a short payload from ROM to KSEG1 and jump through KSEG0.
lui $8,0xbfc0
ori $8,$8,0x800
lui $9,0xa000
ori $9,$9,0x1000
addiu $10,$0,16
copy:
.word 0x790b0000                  # LQ $11,0($8)
.word 0x7d2b0000                  # SQ $11,0($9)
addiu $8,$8,16
addiu $10,$10,-1
bne $10,$0,copy
addiu $9,$9,16
lui $8,0x8000
ori $8,$8,0x1000
jr $8
nop
fail:
addiu $8,$0,33
sb $8,0x180($16)
break 1

# Bootstrap timer interrupt handler. Clear compare, print 'I' and resume.
.org 0x400
mtc0 $0,$11
addiu $8,$0,73
sb $8,0x180($16)
eret
nop

.org 0x800
addiu $8,$0,69
sb $8,0x180($16)                  # E
sb $8,0x180($16)                  # E
lui $9,0x1041
ori $9,$9,0x8001                  # CU0 | BEV | EIE | IM7 | IE
mtc0 $9,$12
mfc0 $10,$9
addiu $10,$10,8
mtc0 $10,$11
addiu $9,$0,69
wait_irq:
beq $8,$9,wait_irq
nop
addiu $8,$0,75
sb $8,0x180($16)                  # K

# Copy the same GIF packet as the direct ELF probe to physical RAM 0x2000.
lui $8,0xbfc0
ori $8,$8,0x1000
lui $9,0xa000
ori $9,$9,0x2000
ori $10,$0,((end-packet)/16)
copy_gif:
.word 0x790b0000
.word 0x7d2b0000
addiu $8,$8,16
addiu $10,$10,-1
bne $10,$0,copy_gif
addiu $9,$9,16

# DMAC channel 2, normal mode. Wait for completion and acknowledge D_STAT.
lui $9,0xb000
ori $9,$9,0xa000
addiu $8,$0,1
sw $8,0x4000($9)
ori $8,$0,0x2000
sw $8,0x10($9)
ori $8,$0,((end-packet)/16)
sw $8,0x20($9)
ori $8,$0,0x101
sw $8,0($9)
wait_dma:
lw $8,0x4010($9)
andi $8,$8,4
beq $8,$0,wait_dma
nop
sw $8,0x4010($9)
addiu $8,$0,68
sb $8,0x180($16)                  # D
break 0
.org 0x900                       # fail assembly if code exceeds copied region
.org 0x1000
.include "sunset-packet.inc"
.org 0x3fffff
.byte 0
