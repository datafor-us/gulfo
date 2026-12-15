! Writes the regular-grid file of tests/abi.rs through the Fortran module, then reads parts
! of it back and checks them. Usage: regular <path> [stream]
! Arrays are the C dimensions reversed: v(x, y, year, entry); positions are 1-based. The
! test values are computed from 0-based positions, as in the C and Python versions.
program regular
  use, intrinsic :: iso_fortran_env, only: int16, int64, real32, real64, error_unit
  use, intrinsic :: ieee_arithmetic, only: ieee_value, ieee_quiet_nan, ieee_is_nan
  use gulfo
  implicit none

  integer, parameter :: H = 300, W = 200
  type(gulfo_file) :: f
  character(len=1024) :: path, arg
  logical :: stream
  logical :: mask(W, H)
  real(real32), allocatable :: d(:, :, :, :), full(:, :, :, :)
  integer(int16), allocatable :: nd(:, :, :)
  integer(int16) :: reg(4, 3, 2)
  integer(int64) :: first
  integer(int64), allocatable :: shp(:)
  integer :: r, c, e, y, dtype, ndim, levels, n_axes, stat, bad
  real(real32) :: got, want
  logical :: written
  character(len=:), allocatable :: s

  call get_command_argument(1, path)
  call get_command_argument(2, arg)
  stream = trim(arg) == 'stream'

  do r = 0, H - 1
    do c = 0, W - 1
      mask(c + 1, r + 1) = .not. (r >= 250 .and. c >= 150) .and. mod(r * 3 + c, 11) /= 0
    end do
  end do

  call gulfo_create_regular(f, trim(path), 'EPSG:32615', [0d0, 10d0, 0d0, 3000d0, 0d0, -10d0], H, W, &
                           mask=mask, attrs='{"title": "t"}', stream=stream)
  call gulfo_create_array(f, 'v', '{"dtype": "float32", "chunks": [1, 2, 64, 64], "overview": "mean",' // &
                         ' "axes": [{"name": "year", "values": [2020, 2030, 2040]}]}')
  call gulfo_create_array(f, 'n', '{"dtype": "int16", "chunks": [2, 128, 128], "fill_value": -1, "overview": "max"}')

  call v_data(0, 2, [0, 1, 2], 0, H, 0, W, d)
  call gulfo_append(f, 'v', '[["scenario", ["a", "b"]], ["n", [1, 2]]]', d, first)
  if (first /= 1) error stop 3

  allocate (nd(W, H, 3))
  do e = 0, 2
    do r = 0, H - 1
      do c = 0, W - 1
        nd(c + 1, r + 1, e + 1) = n_value(e, r, c)
      end do
    end do
  end do
  call gulfo_append(f, 'n', '{"id": [1, 2, 3]}', nd)
  call gulfo_append_catalog(f, 'v', '{"scenario": ["c"], "n": [3]}', first)
  if (first /= 3) error stop 3

  ! start: (x, y, year, entry), 1-based
  call v_data(2, 1, [0, 1, 2], 100, 40, 30, 50, d)
  call gulfo_write(f, 'v', d, [31_int64, 101_int64, 1_int64, 3_int64])
  call v_data(2, 1, [1], 5, 10, 5, 10, d)
  call gulfo_write(f, 'v', d, [6_int64, 6_int64, 2_int64, 3_int64])
  call gulfo_extend_axis(f, 'v', 'year', '[2050]')
  call v_data(0, 1, [3], 0, H, 0, W, d)
  call gulfo_write(f, 'v', d, [1_int64, 1_int64, 4_int64, 1_int64])
  ! a wrong type is an error, not a crash
  call gulfo_write(f, 'v', real(d, real64), [1_int64, 1_int64, 4_int64, 1_int64], stat=stat)
  if (stat == 0) error stop 4
  call gulfo_close(f)

  ! read back
  call gulfo_open(f, trim(path))
  call gulfo_array_info(f, 'v', dtype, ndim, levels, n_axes)
  if (dtype /= GULFO_FLOAT32 .or. ndim /= 4 .or. levels /= 1 .or. n_axes /= 1) error stop 5
  call gulfo_array_shape(f, 'v', shp)
  if (any(shp /= [int(W, int64), int(H, int64), 4_int64, 3_int64])) error stop 6
  allocate (full(W, H, 4, 3))
  call gulfo_read(f, 'v', full)
  bad = 0
  do e = 0, 2
    do y = 0, 3
      do r = 0, H - 1
        do c = 0, W - 1
          got = full(c + 1, r + 1, y + 1, e + 1)
          written = (e < 2 .and. y < 3) .or. (e == 0 .and. y == 3) .or. &
                    (e == 2 .and. r >= 100 .and. r < 140 .and. c >= 30 .and. c < 80 .and. y < 3) .or. &
                    (e == 2 .and. y == 1 .and. r >= 5 .and. r < 15 .and. c >= 5 .and. c < 15)
          if (written .and. mask(c + 1, r + 1)) then
            want = v_value(e, y, r, c)
          else
            want = ieee_value(want, ieee_quiet_nan)
          end if
          if (.not. (got == want .or. (ieee_is_nan(got) .and. ieee_is_nan(want)))) bad = bad + 1
        end do
      end do
    end do
  end do
  if (bad /= 0) then
    write (error_unit, '(i0, a)') bad, ' values differ'
    error stop 7
  end if
  ! entries 2-3 (1-based), rows 11-13, columns 21-24
  call gulfo_read(f, 'n', reg, start=[21_int64, 11_int64, 2_int64])
  do e = 0, 1
    do r = 0, 2
      do c = 0, 3
        if (mask(21 + c, 11 + r)) then
          if (reg(c + 1, r + 1, e + 1) /= n_value(1 + e, 10 + r, 20 + c)) error stop 8
        else
          if (reg(c + 1, r + 1, e + 1) /= -1) error stop 8
        end if
      end do
    end do
  end do
  s = gulfo_catalog_json(f, 'v')
  if (index(s, '"scenario"') == 0) error stop 9
  s = gulfo_info_json(f)
  if (index(s, '"fingerprint"') == 0) error stop 10
  call gulfo_close(f)
  print '(a)', 'ok'

contains

  real(real32) function v_value(e, y, r, c)
    integer, intent(in) :: e, y, r, c
    if (e == 1 .and. r < 64 .and. c < 64) then
      v_value = ieee_value(v_value, ieee_quiet_nan)
    else
      v_value = real(mod(e * 7 + y * 13 + r * 31 + c * 17, 1000), real32) / 10.0_real32
    end if
  end function v_value

  integer(int16) function n_value(e, r, c)
    integer, intent(in) :: e, r, c
    if (mod(r + c, 5) == 0) then
      n_value = -1_int16
    else
      n_value = int(mod(e * 5 + r * 3 + c, 200), int16)
    end if
  end function n_value

  !> v(x, y, year, entry) for entries e0.., axis positions ys, window (r0, c0) of h x w
  subroutine v_data(e0, n, ys, r0, hh, c0, ww, out)
    integer, intent(in) :: e0, n, ys(:), r0, hh, c0, ww
    real(real32), allocatable, intent(out) :: out(:, :, :, :)
    integer :: i, j, rr, cc
    allocate (out(ww, hh, size(ys), n))
    do i = 1, n
      do j = 1, size(ys)
        do rr = 1, hh
          do cc = 1, ww
            out(cc, rr, j, i) = v_value(e0 + i - 1, ys(j), r0 + rr - 1, c0 + cc - 1)
          end do
        end do
      end do
    end do
  end subroutine v_data
end program regular
