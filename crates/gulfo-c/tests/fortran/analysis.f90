! Writes a small file and an analysis on it through the Fortran module, then evaluates the
! analysis and checks it: level 0 against the expression, and level 2 (exact without
! materializing, since nearest overviews are kept by a calculate) against the materialized
! result. Usage: analysis <dir>
program analysis
  use, intrinsic :: iso_fortran_env, only: int16, int32, int64
  use gulfo
  implicit none

  integer, parameter :: H = 37, W = 45
  type(gulfo_file) :: f, m
  type(gulfo_analysis) :: a
  character(len=1024) :: dir
  character(len=:), allocatable :: path, yaml, out
  integer(int16) :: v(W, H, 2)
  integer(int32) :: got(W, H, 2)
  integer(int32), allocatable :: l2(:, :, :), m2(:, :, :)
  integer(int64), allocatable :: shp(:)
  integer :: r, c, e, u, dtype, ndim, levels

  call get_command_argument(1, dir)
  path = trim(dir) // '/v.gulfo'
  yaml = trim(dir) // '/a.gulfo-analysis.yaml'
  out = trim(dir) // '/a.gulfo'

  do e = 0, 1
    do r = 0, H - 1
      do c = 0, W - 1
        v(c + 1, r + 1, e + 1) = int(mod(e * 5 + r * 3 + c, 7), int16)
        if (mod(r + c, 9) == 0) v(c + 1, r + 1, e + 1) = -1
      end do
    end do
  end do
  call gulfo_create_regular(f, path, 'EPSG:32615', [10d0, 0d0, 500d0, 0d0, -10d0, 900d0], H, W, levels=3)
  call gulfo_create_array(f, 'v', '{"dtype": "int16", "chunks": [1, 16, 16], "fill_value": -1, "overview": "nearest"}')
  call gulfo_append(f, 'v', '{"scenario": ["low", "high"]}', v)
  call gulfo_close(f)

  open (newunit=u, file=yaml, status='replace', action='write')
  write (u, '(a)') 'gulfo_analysis: 1'
  write (u, '(a)') 'inputs: {v: {href: v.gulfo, array: v}}'
  write (u, '(a)') 'params: {k: {type: int, default: 1}}'
  write (u, '(a)') 'steps:'
  write (u, '(a)') '  - calculate: v * $k + 100'
  write (u, '(a)') 'outputs:'
  write (u, '(a)') '  y: {dtype: int32, fill: -9}'
  close (u)

  call gulfo_analysis_open(a, yaml, params='{"k": 3}')
  call gulfo_analysis_output_info(a, 'y', dtype=dtype, ndim=ndim, levels=levels)
  if (dtype /= GULFO_INT32 .or. ndim /= 3 .or. levels /= 3) error stop 'output info'
  if (index(gulfo_analysis_info_json(a), '"overview":"nearest"') == 0) error stop 'info json'
  call gulfo_analysis_read(a, 'y', got)
  do e = 1, 2
    do r = 1, H
      do c = 1, W
        if (v(c, r, e) == -1) then
          if (got(c, r, e) /= -9) error stop 'missing value'
        else if (got(c, r, e) /= v(c, r, e) * 3 + 100) then
          error stop 'level 0 value'
        end if
      end do
    end do
  end do
  if (.not. gulfo_analysis_is_exact(a, 'y', 2, GULFO_SPEED)) error stop 'is_exact'

  call gulfo_analysis_shape(a, 'y', shp, level=2)
  if (any(shp /= [12_int64, 10_int64, 2_int64])) error stop 'level 2 shape'
  allocate (l2(shp(1), shp(2), shp(3)), m2(shp(1), shp(2), shp(3)))
  call gulfo_analysis_read(a, 'y', l2, level=2, prefer=GULFO_SPEED)
  call gulfo_analysis_materialize(a, out)
  call gulfo_open(m, out, grids=path)
  call gulfo_read(m, 'y', m2, level=2)
  call gulfo_close(m)
  if (any(l2 /= m2)) error stop 'level 2 values'
  if (.not. gulfo_analysis_use_materialized(a, out)) error stop 'materialized result is not fresh'
  call gulfo_analysis_close(a)

  call gulfo_analysis_open(a, yaml)
  if (gulfo_analysis_use_materialized(a, out)) error stop 'stale result used'
  call gulfo_analysis_close(a)
  print '(a)', 'ok'
end program analysis
