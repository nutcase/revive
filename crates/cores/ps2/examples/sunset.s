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
lui   $8,0x10
ori   $8,$8,0x140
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

.org 0x140
packet:
.long 0x8000+((end-payload)/16),0x10000000,14,0
payload:
.quad 6,0                          # PRIM: sprite
.quad 0x800000008000,0x18          # XYOFFSET_1: (2048,2048)
.quad (239<<48)|(319<<16),0x40    # SCISSOR_1

.macro color rgb
.quad ((\rgb >> 16) & 255) | (\rgb & 0xff00) | ((\rgb & 255) << 16) | 0x80000000,1
.endm
.macro rect x,y,w,h
.quad ((2048+\x)<<4) | ((2048+\y)<<20),5
.quad ((2048+\x+\w)<<4) | ((2048+\y+\h)<<20),5
.endm

# Sky
color 0x101631
rect 0,0,320,240
color 0x22214c
rect 0,18,320,117
color 0x37306d
rect 0,38,320,97
color 0x64428a
rect 0,58,320,77
color 0x9c5295
rect 0,74,320,61
color 0xdd6689
rect 0,92,320,43
color 0xff946c
rect 0,112,320,23
color 0xffce87
rect 0,126,320,9

# Sun and clouds
color 0xffedac
rect 186,57,22,72
rect 178,60,38,66
rect 173,64,48,58
rect 168,69,58,48
rect 164,75,66,36
rect 161,83,72,20
color 0xff946c
rect 156,111,84,2
rect 160,118,80,3
color 0xffb48d
rect 98,89,93,2
rect 118,86,36,3
rect 210,98,99,2
rect 250,95,32,3
rect 41,77,50,2
color 0xf7d9cf
rect 29,27,1,1
rect 63,11,1,1
rect 143,29,1,1
rect 213,19,1,1
rect 299,30,1,1
rect 158,48,1,1
rect 282,11,1,1
rect 24,53,1,1
rect 84,37,5,1
rect 86,35,1,5
rect 254,46,3,1
rect 255,45,1,3

# Distant rock formations
color 0x603665
rect 0,123,129,12
rect 0,114,107,13
rect 48,103,41,13
rect 54,97,22,9
rect 97,119,19,8
rect 117,129,42,6
rect 222,127,98,8
rect 238,119,82,9
rect 247,112,19,10
rect 272,114,48,7

# Sea and reflections
color 0x2a2b60
rect 0,135,320,105
color 0x765088
rect 0,135,320,21
rect 22,160,222,3
rect 66,169,240,2
rect 28,177,110,1
rect 97,187,124,2
color 0xd77296
rect 72,135,220,3
rect 140,141,124,3
rect 115,147,117,2
rect 101,152,147,2
rect 178,158,58,3
rect 129,166,90,2
rect 187,175,28,2
rect 156,182,43,2
rect 182,192,25,2
color 0xffb078
rect 154,135,86,3
rect 165,139,66,2
rect 147,144,31,2
rect 182,144,47,2
rect 170,149,43,2
rect 189,153,44,2
rect 160,159,48,2
rect 185,166,24,1
rect 190,174,16,1
color 0xffedac
rect 174,135,43,2
rect 191,141,27,2
rect 169,145,23,1
rect 178,152,24,1
rect 200,157,16,1
rect 176,165,11,1

# Foreground headlands
color 0x101631
rect 0,143,75,6
rect 0,134,56,11
rect 0,126,40,10
rect 0,118,20,12
rect 245,138,75,5
rect 264,129,56,12
rect 283,122,37,12
rect 296,115,24,9
rect 0,218,320,22
rect 0,207,119,14
rect 0,197,82,13
rect 0,188,45,10
rect 226,205,94,14
rect 257,187,63,19
rect 280,175,40,14
rect 149,213,51,6

.macro pine x,y
rect \x,\y,3,52
rect \x-2,\y+8,7,8
rect \x-5,\y+13,13,5
rect \x-3,\y+18,9,6
rect \x-7,\y+22,17,5
rect \x-10,\y+26,23,4
rect \x-6,\y+30,15,6
rect \x-11,\y+35,25,5
rect \x-14,\y+39,31,4
.endm
pine 26,91
pine 304,73
pine 279,85
pine 21,143
pine 57,155
pine 290,131
pine 267,150
end:
