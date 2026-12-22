/* The 2 MB of flash memory of the board (RP2040-Zero), shared by the loader and the firmware.
   The loader comes first and never changes. The firmware runs from ACTIVE; a new one is received in
   DFU, and the loader swaps the two at the next start. STATE says where that stands. */
_active = 0x10007000;
_active_size = 96K;

__bootloader_state_start  = 0x6000;
__bootloader_state_end    = 0x7000;
__bootloader_active_start = _active - 0x10000000;
__bootloader_active_end   = _active - 0x10000000 + _active_size;
__bootloader_dfu_start    = __bootloader_active_end;
__bootloader_dfu_end      = __bootloader_active_end + _active_size + 4K;
