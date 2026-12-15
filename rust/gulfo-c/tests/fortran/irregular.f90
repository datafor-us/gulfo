! Writes the irregular-grid file of tests/abi.rs through the Fortran module (on the grid of
! <grid>, embedded, referenced, or a subset of every third cell), then compacts it to
! <path>.c.gulfo. Usage: irregular <path> <grid> embed|reference|subset
! w(cell, k, entry): the C dimensions reversed.
program irregular
  use, intrinsic :: iso_fortran_env, only: int64, real64
  use, intrinsic :: ieee_arithmetic, only: ieee_value, ieee_quiet_nan
  use gulfo
  implicit none

  type(gulfo_file) :: f
  character(len=1024) :: path, grid, how
  integer(int64), allocatable :: ids(:), cells(:), got(:)
  integer(int64) :: m, before, after, first
  real(real64), allocatable :: d(:, :, :)
  integer :: e, j, i, stat
  logical :: subset

  call get_command_argument(1, path)
  call get_command_argument(2, grid)
  call get_command_argument(3, how)
  subset = trim(how) == 'subset'

  ! errors come back through stat, with a message
  call gulfo_open(f, trim(path) // '.missing', stat=stat)
  if (stat == 0 .or. len(gulfo_last_error()) == 0) error stop 2

  if (subset) then
    call gulfo_open(f, trim(grid))
    call gulfo_grid_cells(f, ids)
    call gulfo_close(f)
    if (size(ids) == 0) error stop 3
    cells = ids(1::3)
    call gulfo_create_on_grid(f, trim(path), trim(grid), how=GULFO_REFERENCE, cells=cells)
  else if (trim(how) == 'embed') then
    call gulfo_create_on_grid(f, trim(path), trim(grid))
  else
    call gulfo_create_on_grid(f, trim(path), trim(grid), how=GULFO_REFERENCE)
  end if
  ! the cells of the new file are those asked for
  call gulfo_grid_cells(f, got)
  m = size(got)
  if (m == 0) error stop 4
  if (subset) then
    if (m /= size(cells)) error stop 4
    if (any(got /= cells)) error stop 4
    call gulfo_create_array(f, 'w', '{"dtype": "float64", "chunks": [1, 2, 64],' // &
                           ' "axes": [{"name": "k", "values": ["x", "z", "y"]}]}')
  else
    call gulfo_create_array(f, 'w', '{"dtype": "float64", "chunks": [1, 2, 64], "overview": "mean",' // &
                           ' "axes": [{"name": "k", "values": ["x", "z", "y"]}]}')
  end if
  allocate (d(m, 3, 2))
  do e = 0, 1
    do j = 0, 2
      do i = 0, int(m) - 1
        if (mod(i, 9) == 0) then
          d(i + 1, j + 1, e + 1) = ieee_value(1d0, ieee_quiet_nan)
        else
          d(i + 1, j + 1, e + 1) = real(mod(e * 11 + j * 7 + i * 13, 500), real64) / 4d0
        end if
      end do
    end do
  end do
  call gulfo_append(f, 'w', '{"run": [10, 20]}', d, first)
  if (first /= 1) error stop 5
  call gulfo_close(f)

  call gulfo_compact(trim(path), dst=trim(path) // '.c.gulfo', grids=trim(grid), size_before=before, size_after=after)
  if (before <= 0 .or. after <= 0) error stop 6
  print '(a)', 'ok'
end program irregular
