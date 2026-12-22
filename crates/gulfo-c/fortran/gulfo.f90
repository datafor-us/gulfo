!> Gulfo: Fortran interface to the Gulfo geospatial array format, over the C interface
!> (include/gulfo.h; link with libgulfo_c). Fortran 2018.
!>
!> Arrays are the C layout seen from Fortran: an array with dimensions (entry, *axes, y, x)
!> (regular grid) or (entry, *axes, cell) (irregular) is a Fortran array with those
!> dimensions reversed, e.g. data(nx, ny, nyears, nentries). Positions (start) are 1-based
!> and in Fortran dimension order too. Shapes from gulfo_array_shape are in Fortran order.
!>
!> Every procedure takes an optional stat: 0 on success, nonzero on error (the message is
!> gulfo_last_error()). Without stat, an error prints the message and stops the program.
module gulfo
  use, intrinsic :: iso_c_binding
  use, intrinsic :: iso_fortran_env, only: int8, int16, int32, int64, real32, real64, error_unit
  implicit none
  private

  public :: gulfo_file, gulfo_version, gulfo_last_error
  public :: gulfo_open, gulfo_create_regular, gulfo_create_on_grid, gulfo_set_compaction, gulfo_set_attrs
  public :: gulfo_flush, gulfo_close, gulfo_compact
  public :: gulfo_create_array, gulfo_append, gulfo_append_catalog, gulfo_write, gulfo_extend_axis
  public :: gulfo_info_json, gulfo_catalog_json, gulfo_grid_cells, gulfo_array_info, gulfo_array_shape, gulfo_read
  public :: gulfo_analysis, gulfo_analysis_open, gulfo_analysis_open_id, gulfo_analysis_close, gulfo_analysis_info_json
  public :: gulfo_analysis_catalog_json, gulfo_analysis_output_info, gulfo_analysis_shape, gulfo_analysis_read
  public :: gulfo_analysis_is_exact, gulfo_analysis_materialize, gulfo_analysis_use_materialized

  integer, parameter, public :: GULFO_INT8 = 1, GULFO_INT16 = 2, GULFO_INT32 = 3, GULFO_INT64 = 4, &
                                GULFO_UINT8 = 5, GULFO_UINT16 = 6, GULFO_UINT32 = 7, GULFO_UINT64 = 8, &
                                GULFO_FLOAT32 = 9, GULFO_FLOAT64 = 10, GULFO_BOOL = 11
  integer, parameter, public :: GULFO_EMBED = 0, GULFO_REFERENCE = 1
  integer, parameter, public :: GULFO_MERGE_NONE = 0, GULFO_MERGE_ALL = 1, GULFO_MERGE_FULL = 2
  integer, parameter, public :: GULFO_EXACT = 0, GULFO_SPEED = 1

  !> An open file.
  type :: gulfo_file
    type(c_ptr) :: ptr = c_null_ptr
  end type gulfo_file

  !> A built analysis (ANALYSIS.md).
  type :: gulfo_analysis
    type(c_ptr) :: ptr = c_null_ptr
  end type gulfo_analysis

  !> Append entries with their data: gulfo_append(f, name, catalog, data[, first][, stat]).
  interface gulfo_append
    module procedure append_i1, append_i2, append_i4, append_i8, append_r4, append_r8
  end interface gulfo_append

  !> Write a region at level 0: gulfo_write(f, name, data[, start][, stat]).
  interface gulfo_write
    module procedure write_i1, write_i2, write_i4, write_i8, write_r4, write_r8
  end interface gulfo_write

  !> Read a region (the shape of out) at a level: gulfo_read(f, name, out[, start][, level][, stat]).
  interface gulfo_read
    module procedure read_i1, read_i2, read_i4, read_i8, read_r4, read_r8
  end interface gulfo_read

  !> Evaluate a region (the shape of out) of an analysis output at a level:
  !> gulfo_analysis_read(a, name, out[, start][, level][, prefer][, stat]); prefer is
  !> GULFO_EXACT (the default) or GULFO_SPEED.
  interface gulfo_analysis_read
    module procedure aread_i1, aread_i2, aread_i4, aread_i8, aread_r4, aread_r8
  end interface gulfo_analysis_read

  interface
    function c_version() bind(C, name="gulfo_version") result(p)
      import :: c_ptr
      type(c_ptr) :: p
    end function c_version

    function c_last_error(buf, len) bind(C, name="gulfo_last_error") result(n)
      import :: c_ptr, c_size_t, c_int64_t
      type(c_ptr), value :: buf
      integer(c_size_t), value :: len
      integer(c_int64_t) :: n
    end function c_last_error

    function c_open(path, mode, grids, out) bind(C, name="gulfo_open") result(rc)
      import :: c_char, c_ptr, c_int
      character(kind=c_char), intent(in) :: path(*), mode(*)
      type(c_ptr), value :: grids
      type(c_ptr), intent(out) :: out
      integer(c_int) :: rc
    end function c_open

    function c_create_regular(path, crs, transform, nrows, ncols, mask, levels, attrs, stream, out) &
        bind(C, name="gulfo_create_regular") result(rc)
      import :: c_char, c_double, c_int64_t, c_ptr, c_int
      character(kind=c_char), intent(in) :: path(*), crs(*)
      real(c_double), intent(in) :: transform(6)
      integer(c_int64_t), value :: nrows, ncols
      type(c_ptr), value :: mask
      integer(c_int), value :: levels
      type(c_ptr), value :: attrs
      integer(c_int), value :: stream
      type(c_ptr), intent(out) :: out
      integer(c_int) :: rc
    end function c_create_regular

    function c_create_on_grid(path, grid_path, how, cells, n_cells, attrs, stream, out) &
        bind(C, name="gulfo_create_on_grid") result(rc)
      import :: c_char, c_int, c_ptr, c_int64_t
      character(kind=c_char), intent(in) :: path(*), grid_path(*)
      integer(c_int), value :: how
      type(c_ptr), value :: cells
      integer(c_int64_t), value :: n_cells
      type(c_ptr), value :: attrs
      integer(c_int), value :: stream
      type(c_ptr), intent(out) :: out
      integer(c_int) :: rc
    end function c_create_on_grid

    function c_set_compaction(f, threshold, merge_full) bind(C, name="gulfo_set_compaction") result(rc)
      import :: c_ptr, c_double, c_int
      type(c_ptr), value :: f
      real(c_double), value :: threshold
      integer(c_int), value :: merge_full
      integer(c_int) :: rc
    end function c_set_compaction

    function c_set_attrs(f, attrs) bind(C, name="gulfo_set_attrs") result(rc)
      import :: c_ptr, c_char, c_int
      type(c_ptr), value :: f
      character(kind=c_char), intent(in) :: attrs(*)
      integer(c_int) :: rc
    end function c_set_attrs

    function c_flush(f) bind(C, name="gulfo_flush") result(rc)
      import :: c_ptr, c_int
      type(c_ptr), value :: f
      integer(c_int) :: rc
    end function c_flush

    function c_close(f) bind(C, name="gulfo_close") result(rc)
      import :: c_ptr, c_int
      type(c_ptr), value :: f
      integer(c_int) :: rc
    end function c_close

    function c_compact(src, dst, slack, merge, grids, size_before, size_after) bind(C, name="gulfo_compact") result(rc)
      import :: c_char, c_ptr, c_double, c_int, c_int64_t
      character(kind=c_char), intent(in) :: src(*)
      type(c_ptr), value :: dst
      real(c_double), value :: slack
      integer(c_int), value :: merge
      type(c_ptr), value :: grids
      integer(c_int64_t), intent(out) :: size_before, size_after
      integer(c_int) :: rc
    end function c_compact

    function c_create_array(f, name, spec) bind(C, name="gulfo_create_array") result(rc)
      import :: c_ptr, c_char, c_int
      type(c_ptr), value :: f
      character(kind=c_char), intent(in) :: name(*), spec(*)
      integer(c_int) :: rc
    end function c_create_array

    function c_append(f, name, catalog, dtype, data, first) bind(C, name="gulfo_append") result(rc)
      import :: c_ptr, c_char, c_int, c_int64_t
      type(c_ptr), value :: f
      character(kind=c_char), intent(in) :: name(*), catalog(*)
      integer(c_int), value :: dtype
      type(c_ptr), value :: data
      integer(c_int64_t), intent(out) :: first
      integer(c_int) :: rc
    end function c_append

    function c_write(f, name, dtype, data, ndim, shape, entry, axis_starts, row0, col0) &
        bind(C, name="gulfo_write") result(rc)
      import :: c_ptr, c_char, c_int, c_int64_t
      type(c_ptr), value :: f
      character(kind=c_char), intent(in) :: name(*)
      integer(c_int), value :: dtype
      type(c_ptr), value :: data
      integer(c_int), value :: ndim
      integer(c_int64_t), intent(in) :: shape(*)
      integer(c_int64_t), value :: entry
      integer(c_int64_t), intent(in) :: axis_starts(*)
      integer(c_int64_t), value :: row0, col0
      integer(c_int) :: rc
    end function c_write

    function c_extend_axis(f, name, axis, values) bind(C, name="gulfo_extend_axis") result(rc)
      import :: c_ptr, c_char, c_int
      type(c_ptr), value :: f
      character(kind=c_char), intent(in) :: name(*), axis(*), values(*)
      integer(c_int) :: rc
    end function c_extend_axis

    function c_info_json(f, buf, len) bind(C, name="gulfo_info_json") result(n)
      import :: c_ptr, c_size_t, c_int64_t
      type(c_ptr), value :: f, buf
      integer(c_size_t), value :: len
      integer(c_int64_t) :: n
    end function c_info_json

    function c_catalog_json(f, name, buf, len) bind(C, name="gulfo_catalog_json") result(n)
      import :: c_ptr, c_char, c_size_t, c_int64_t
      type(c_ptr), value :: f
      character(kind=c_char), intent(in) :: name(*)
      type(c_ptr), value :: buf
      integer(c_size_t), value :: len
      integer(c_int64_t) :: n
    end function c_catalog_json

    function c_grid_cells(f, level, ids, len) bind(C, name="gulfo_grid_cells") result(n)
      import :: c_ptr, c_int, c_size_t, c_int64_t
      type(c_ptr), value :: f
      integer(c_int), value :: level
      type(c_ptr), value :: ids
      integer(c_size_t), value :: len
      integer(c_int64_t) :: n
    end function c_grid_cells

    function c_array_info(f, name, dtype, ndim, levels, n_axes) bind(C, name="gulfo_array_info") result(rc)
      import :: c_ptr, c_char, c_int
      type(c_ptr), value :: f
      character(kind=c_char), intent(in) :: name(*)
      integer(c_int), intent(out) :: dtype, ndim, levels, n_axes
      integer(c_int) :: rc
    end function c_array_info

    function c_array_shape(f, name, level, shape) bind(C, name="gulfo_array_shape") result(rc)
      import :: c_ptr, c_char, c_int, c_int64_t
      type(c_ptr), value :: f
      character(kind=c_char), intent(in) :: name(*)
      integer(c_int), value :: level
      integer(c_int64_t), intent(out) :: shape(*)
      integer(c_int) :: rc
    end function c_array_shape

    function c_read(f, name, level, dtype, start, count, out) bind(C, name="gulfo_read") result(rc)
      import :: c_ptr, c_char, c_int, c_int64_t
      type(c_ptr), value :: f
      character(kind=c_char), intent(in) :: name(*)
      integer(c_int), value :: level, dtype
      integer(c_int64_t), intent(in) :: start(*), count(*)
      type(c_ptr), value :: out
      integer(c_int) :: rc
    end function c_read

    function c_analysis_open(path, library, params, grids, out) bind(C, name="gulfo_analysis_open") result(rc)
      import :: c_ptr, c_char, c_int
      character(kind=c_char), intent(in) :: path(*)
      type(c_ptr), value :: library, params, grids
      type(c_ptr), intent(out) :: out
      integer(c_int) :: rc
    end function c_analysis_open

    function c_analysis_open_id(library, id, params, grids, out) bind(C, name="gulfo_analysis_open_id") result(rc)
      import :: c_ptr, c_char, c_int
      character(kind=c_char), intent(in) :: library(*), id(*)
      type(c_ptr), value :: params, grids
      type(c_ptr), intent(out) :: out
      integer(c_int) :: rc
    end function c_analysis_open_id

    subroutine c_analysis_close(a) bind(C, name="gulfo_analysis_close")
      import :: c_ptr
      type(c_ptr), value :: a
    end subroutine c_analysis_close

    function c_analysis_info_json(a, buf, len) bind(C, name="gulfo_analysis_info_json") result(n)
      import :: c_ptr, c_size_t, c_int64_t
      type(c_ptr), value :: a, buf
      integer(c_size_t), value :: len
      integer(c_int64_t) :: n
    end function c_analysis_info_json

    function c_analysis_catalog_json(a, name, buf, len) bind(C, name="gulfo_analysis_catalog_json") result(n)
      import :: c_ptr, c_char, c_size_t, c_int64_t
      type(c_ptr), value :: a
      character(kind=c_char), intent(in) :: name(*)
      type(c_ptr), value :: buf
      integer(c_size_t), value :: len
      integer(c_int64_t) :: n
    end function c_analysis_catalog_json

    function c_analysis_output_info(a, name, dtype, ndim, levels, n_axes) &
      bind(C, name="gulfo_analysis_output_info") result(rc)
      import :: c_ptr, c_char, c_int
      type(c_ptr), value :: a
      character(kind=c_char), intent(in) :: name(*)
      integer(c_int), intent(out) :: dtype, ndim, levels, n_axes
      integer(c_int) :: rc
    end function c_analysis_output_info

    function c_analysis_shape(a, name, level, shape) bind(C, name="gulfo_analysis_shape") result(rc)
      import :: c_ptr, c_char, c_int, c_int64_t
      type(c_ptr), value :: a
      character(kind=c_char), intent(in) :: name(*)
      integer(c_int), value :: level
      integer(c_int64_t), intent(out) :: shape(*)
      integer(c_int) :: rc
    end function c_analysis_shape

    function c_analysis_read(a, name, level, prefer, dtype, start, count, out) &
      bind(C, name="gulfo_analysis_read") result(rc)
      import :: c_ptr, c_char, c_int, c_int64_t
      type(c_ptr), value :: a
      character(kind=c_char), intent(in) :: name(*)
      integer(c_int), value :: level, prefer, dtype
      integer(c_int64_t), intent(in) :: start(*), count(*)
      type(c_ptr), value :: out
      integer(c_int) :: rc
    end function c_analysis_read

    function c_analysis_is_exact(a, name, level, prefer) bind(C, name="gulfo_analysis_is_exact") result(rc)
      import :: c_ptr, c_char, c_int
      type(c_ptr), value :: a
      character(kind=c_char), intent(in) :: name(*)
      integer(c_int), value :: level, prefer
      integer(c_int) :: rc
    end function c_analysis_is_exact

    function c_analysis_materialize(a, path) bind(C, name="gulfo_analysis_materialize") result(rc)
      import :: c_ptr, c_int
      type(c_ptr), value :: a, path
      integer(c_int) :: rc
    end function c_analysis_materialize

    function c_analysis_use_materialized(a, path) bind(C, name="gulfo_analysis_use_materialized") result(rc)
      import :: c_ptr, c_char, c_int
      type(c_ptr), value :: a
      character(kind=c_char), intent(in) :: path(*)
      integer(c_int) :: rc
    end function c_analysis_use_materialized

    function c_strlen(s) bind(C, name="strlen") result(n)
      import :: c_ptr, c_size_t
      type(c_ptr), value :: s
      integer(c_size_t) :: n
    end function c_strlen
  end interface

contains

  ! --- helpers -----------------------------------------------------------------------------

  !> s as a NUL-terminated C string.
  pure function cstr(s) result(r)
    character(*), intent(in) :: s
    character(kind=c_char) :: r(len(s) + 1)
    integer :: i
    do i = 1, len(s)
      r(i) = s(i:i)
    end do
    r(len(s) + 1) = c_null_char
  end function cstr

  !> Set stat, or stop with the message on error when stat is absent.
  subroutine finish(rc, stat)
    integer(c_int), intent(in) :: rc
    integer, intent(out), optional :: stat
    if (present(stat)) then
      stat = int(rc)
    else if (rc /= 0) then
      write (error_unit, '(2a)') 'gulfo: ', gulfo_last_error()
      error stop 1
    end if
  end subroutine finish

  !> Fortran string from n bytes of buf.
  function fstr(buf, n) result(s)
    character(kind=c_char), intent(in) :: buf(:)
    integer, intent(in) :: n
    character(len=n) :: s
    integer :: i
    do i = 1, n
      s(i:i) = buf(i)
    end do
  end function fstr

  !> C start (0-based, C order) from a Fortran start (1-based, Fortran order) of ndim values.
  subroutine c_start(start, ndim, out)
    integer(int64), intent(in), optional :: start(:)
    integer, intent(in) :: ndim
    integer(c_int64_t), intent(out) :: out(ndim)
    integer :: i
    out = 0
    if (present(start)) then
      do i = 1, min(ndim, size(start))
        out(ndim + 1 - i) = start(i) - 1
      end do
    end if
  end subroutine c_start

  ! --- library ------------------------------------------------------------------------------

  !> The library version.
  function gulfo_version() result(s)
    character(len=:), allocatable :: s
    type(c_ptr) :: p
    character(kind=c_char), pointer :: c(:)
    integer :: n
    p = c_version()
    n = int(c_strlen(p))
    call c_f_pointer(p, c, [n])
    s = fstr(c, n)
  end function gulfo_version

  !> The calling thread's last error message.
  function gulfo_last_error() result(s)
    character(len=:), allocatable :: s
    character(kind=c_char), allocatable, target :: buf(:)
    integer(c_int64_t) :: n
    n = c_last_error(c_null_ptr, 0_c_size_t)
    allocate (buf(n + 1))
    n = c_last_error(c_loc(buf), int(n + 1, c_size_t))
    s = fstr(buf, int(n))
  end function gulfo_last_error

  ! --- files --------------------------------------------------------------------------------

  !> Open for reading (mode "r", the default) or appending ("a"). grids: where to find a grid
  !> the file references (a grid file, directory, library .json, or a JSON array of those).
  subroutine gulfo_open(f, path, mode, grids, stat)
    type(gulfo_file), intent(out) :: f
    character(*), intent(in) :: path
    character(*), intent(in), optional :: mode, grids
    integer, intent(out), optional :: stat
    character(kind=c_char), allocatable, target :: g(:)
    type(c_ptr) :: gp
    gp = c_null_ptr
    if (present(grids)) then
      g = cstr(grids)
      gp = c_loc(g)
    end if
    if (present(mode)) then
      call finish(c_open(cstr(path), cstr(mode), gp, f%ptr), stat)
    else
      call finish(c_open(cstr(path), cstr("r"), gp, f%ptr), stat)
    end if
  end subroutine gulfo_open

  !> Create a file on a new regular grid of nrows x ncols cells. transform: (x0, dx, rx, y0,
  !> ry, dy) as in GDAL. mask(ncols, nrows): .true. for valid cells. levels: overview levels
  !> (default: until the larger side is at most 256). attrs: a JSON object. stream: write
  !> a stream (SPEC §7).
  subroutine gulfo_create_regular(f, path, crs, transform, nrows, ncols, mask, levels, attrs, stream, stat)
    type(gulfo_file), intent(out) :: f
    character(*), intent(in) :: path, crs
    real(real64), intent(in) :: transform(6)
    integer, intent(in) :: nrows, ncols
    logical, intent(in), optional :: mask(:, :)
    integer, intent(in), optional :: levels
    character(*), intent(in), optional :: attrs
    logical, intent(in), optional :: stream
    integer, intent(out), optional :: stat
    integer(c_int8_t), allocatable, target :: m(:)
    character(kind=c_char), allocatable, target :: a(:)
    type(c_ptr) :: mp, ap
    integer(c_int) :: lv, st
    mp = c_null_ptr
    ap = c_null_ptr
    lv = -1
    st = 0
    if (present(mask)) then
      if (size(mask, 1) /= ncols .or. size(mask, 2) /= nrows) then
        write (error_unit, '(a)') 'gulfo: mask must have shape (ncols, nrows)'
        if (present(stat)) then
          stat = -1
          return
        end if
        error stop 1
      end if
      m = merge(1_c_int8_t, 0_c_int8_t, reshape(mask, [size(mask)]))
      mp = c_loc(m)
    end if
    if (present(attrs)) then
      a = cstr(attrs)
      ap = c_loc(a)
    end if
    if (present(levels)) lv = int(levels, c_int)
    if (present(stream)) then
      if (stream) st = 1
    end if
    call finish(c_create_regular(cstr(path), cstr(crs), real(transform, c_double), int(nrows, c_int64_t), &
                                 int(ncols, c_int64_t), mp, lv, ap, st, f%ptr), stat)
  end subroutine gulfo_create_regular

  !> Create a file on the grid of grid_path, embedded (GULFO_EMBED, the default) or referenced
  !> (GULFO_REFERENCE). cells: level-0 cell ids of an irregular grid, in storage order, for a
  !> file that covers only those (needs GULFO_REFERENCE; no overview levels).
  subroutine gulfo_create_on_grid(f, path, grid_path, how, cells, attrs, stream, stat)
    type(gulfo_file), intent(out) :: f
    character(*), intent(in) :: path, grid_path
    integer, intent(in), optional :: how
    integer(int64), intent(in), optional, target :: cells(:)
    character(*), intent(in), optional :: attrs
    logical, intent(in), optional :: stream
    integer, intent(out), optional :: stat
    character(kind=c_char), allocatable, target :: a(:)
    integer(c_int64_t), allocatable, target :: ids(:)
    type(c_ptr) :: ap, cp
    integer(c_int) :: h, st
    integer(c_int64_t) :: n
    ap = c_null_ptr
    cp = c_null_ptr
    n = 0
    h = GULFO_EMBED
    st = 0
    if (present(how)) h = int(how, c_int)
    if (present(cells)) then
      ids = int(cells, c_int64_t)
      n = size(ids)
      cp = c_loc(ids)
    end if
    if (present(attrs)) then
      a = cstr(attrs)
      ap = c_loc(a)
    end if
    if (present(stream)) then
      if (stream) st = 1
    end if
    call finish(c_create_on_grid(cstr(path), cstr(grid_path), h, cp, n, ap, st, f%ptr), stat)
  end subroutine gulfo_create_on_grid

  !> For an append session: compact in place on close (merging full chunks only) when the
  !> file exceeds threshold times its live bytes (<= 0: never), or with merge_full when a
  !> chunk written in slices is now full.
  subroutine gulfo_set_compaction(f, threshold, merge_full, stat)
    type(gulfo_file), intent(in) :: f
    real(real64), intent(in) :: threshold
    logical, intent(in) :: merge_full
    integer, intent(out), optional :: stat
    call finish(c_set_compaction(f%ptr, real(threshold, c_double), merge(1_c_int, 0_c_int, merge_full)), stat)
  end subroutine gulfo_set_compaction

  !> Replace the file attributes (a JSON object).
  subroutine gulfo_set_attrs(f, attrs, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: attrs
    integer, intent(out), optional :: stat
    call finish(c_set_attrs(f%ptr, cstr(attrs)), stat)
  end subroutine gulfo_set_attrs

  !> Commit what has been written so far.
  subroutine gulfo_flush(f, stat)
    type(gulfo_file), intent(in) :: f
    integer, intent(out), optional :: stat
    call finish(c_flush(f%ptr), stat)
  end subroutine gulfo_flush

  !> Flush (when writing) and close. The handle is released even on error.
  subroutine gulfo_close(f, stat)
    type(gulfo_file), intent(inout) :: f
    integer, intent(out), optional :: stat
    integer(c_int) :: rc
    rc = c_close(f%ptr)
    f%ptr = c_null_ptr
    call finish(rc, stat)
  end subroutine gulfo_close

  !> Reclaim dead space and merge slices: in place, or to dst. merge: GULFO_MERGE_ALL (the
  !> default), GULFO_MERGE_FULL or GULFO_MERGE_NONE. slack: default 0.01.
  subroutine gulfo_compact(src, dst, slack, merge, grids, size_before, size_after, stat)
    character(*), intent(in) :: src
    character(*), intent(in), optional :: dst, grids
    real(real64), intent(in), optional :: slack
    integer, intent(in), optional :: merge
    integer(int64), intent(out), optional :: size_before, size_after
    integer, intent(out), optional :: stat
    character(kind=c_char), allocatable, target :: d(:), g(:)
    type(c_ptr) :: dp, gp
    real(c_double) :: sl
    integer(c_int) :: mg
    integer(c_int64_t) :: b, a
    dp = c_null_ptr
    gp = c_null_ptr
    sl = 0.01_c_double
    mg = GULFO_MERGE_ALL
    b = 0
    a = 0
    if (present(dst)) then
      d = cstr(dst)
      dp = c_loc(d)
    end if
    if (present(grids)) then
      g = cstr(grids)
      gp = c_loc(g)
    end if
    if (present(slack)) sl = real(slack, c_double)
    if (present(merge)) mg = int(merge, c_int)
    call finish(c_compact(cstr(src), dp, sl, mg, gp, b, a), stat)
    if (present(size_before)) size_before = b
    if (present(size_after)) size_after = a
  end subroutine gulfo_compact

  ! --- arrays -------------------------------------------------------------------------------

  !> Define an array from a JSON spec (see gulfo.h; chunks and axes in C dimension order).
  subroutine gulfo_create_array(f, name, spec, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name, spec
    integer, intent(out), optional :: stat
    call finish(c_create_array(f%ptr, cstr(name), cstr(spec)), stat)
  end subroutine gulfo_create_array

  !> Append catalog rows without data (write regions later with gulfo_write). catalog: JSON,
  !> {"column": [values], ...} or [["column", [values]], ...]. first: the first new entry
  !> (1-based).
  subroutine gulfo_append_catalog(f, name, catalog, first, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name, catalog
    integer(int64), intent(out), optional :: first
    integer, intent(out), optional :: stat
    call append_any(f, name, catalog, 0, c_null_ptr, first, stat)
  end subroutine gulfo_append_catalog

  subroutine append_any(f, name, catalog, dtype, data, first, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name, catalog
    integer, intent(in) :: dtype
    type(c_ptr), intent(in) :: data
    integer(int64), intent(out), optional :: first
    integer, intent(out), optional :: stat
    integer(c_int64_t) :: e
    e = -1
    call finish(c_append(f%ptr, cstr(name), cstr(catalog), int(dtype, c_int), data, e), stat)
    if (present(first)) first = e + 1
  end subroutine append_any

  !> Write data with start (1-based, Fortran order; default all 1). For irregular grids the
  !> cell dimension is written whole.
  subroutine write_any(f, name, dtype, data, shp, start, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name
    integer, intent(in) :: dtype
    type(c_ptr), intent(in) :: data
    integer, intent(in) :: shp(:)
    integer(int64), intent(in), optional :: start(:)
    integer, intent(out), optional :: stat
    integer(c_int) :: dt, nd, lv, na
    integer(c_int64_t), allocatable :: cs(:), st(:), axes(:)
    integer(c_int64_t) :: row0, col0
    integer :: n, i, k
    call finish(c_array_info(f%ptr, cstr(name), dt, nd, lv, na), stat)
    if (present(stat)) then
      if (stat /= 0) return
    end if
    n = size(shp)
    allocate (cs(n), st(n))
    do i = 1, n
      cs(n + 1 - i) = shp(i)
    end do
    call c_start(start, n, st)
    k = int(na)
    allocate (axes(max(k, 1)))
    axes = 0
    if (k > 0) axes(1:k) = st(2:1 + k)
    row0 = 0
    col0 = 0
    if (n - 1 - k == 2) then
      row0 = st(n - 1)
      col0 = st(n)
    end if
    call finish(c_write(f%ptr, cstr(name), int(dtype, c_int), data, int(n, c_int), cs, st(1), axes, row0, col0), stat)
  end subroutine write_any

  subroutine read_any(f, name, dtype, out, shp, start, level, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name
    integer, intent(in) :: dtype
    type(c_ptr), intent(in) :: out
    integer, intent(in) :: shp(:)
    integer(int64), intent(in), optional :: start(:)
    integer, intent(in), optional :: level
    integer, intent(out), optional :: stat
    integer(c_int64_t), allocatable :: cs(:), st(:)
    integer(c_int) :: lv
    integer :: n, i
    n = size(shp)
    allocate (cs(n), st(n))
    do i = 1, n
      cs(n + 1 - i) = shp(i)
    end do
    call c_start(start, n, st)
    lv = 0
    if (present(level)) lv = int(level, c_int)
    call finish(c_read(f%ptr, cstr(name), lv, int(dtype, c_int), st, cs, out), stat)
  end subroutine read_any

  !> Append values (a JSON array) to a named axis.
  subroutine gulfo_extend_axis(f, name, axis, values, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name, axis, values
    integer, intent(out), optional :: stat
    call finish(c_extend_axis(f%ptr, cstr(name), cstr(axis), cstr(values)), stat)
  end subroutine gulfo_extend_axis

  ! --- reading ------------------------------------------------------------------------------

  !> The file as JSON (see gulfo.h).
  function gulfo_info_json(f) result(s)
    type(gulfo_file), intent(in) :: f
    character(len=:), allocatable :: s
    character(kind=c_char), allocatable, target :: buf(:)
    integer(c_int64_t) :: n
    n = c_info_json(f%ptr, c_null_ptr, 0_c_size_t)
    if (n < 0) then
      s = ''
      return
    end if
    allocate (buf(n + 1))
    n = c_info_json(f%ptr, c_loc(buf), int(n + 1, c_size_t))
    s = fstr(buf, int(n))
  end function gulfo_info_json

  !> An array's catalog as JSON: {"rows", "columns": [{"name", "type", "values"}]}.
  function gulfo_catalog_json(f, name) result(s)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name
    character(len=:), allocatable :: s
    character(kind=c_char), allocatable, target :: buf(:)
    integer(c_int64_t) :: n
    n = c_catalog_json(f%ptr, cstr(name), c_null_ptr, 0_c_size_t)
    if (n < 0) then
      s = ''
      return
    end if
    allocate (buf(n + 1))
    n = c_catalog_json(f%ptr, cstr(name), c_loc(buf), int(n + 1, c_size_t))
    s = fstr(buf, int(n))
  end function gulfo_catalog_json

  !> Cell ids of the file's irregular grid (or subset of one) at an overview level (default
  !> 0), in storage order.
  subroutine gulfo_grid_cells(f, ids, level, stat)
    type(gulfo_file), intent(in) :: f
    integer(int64), allocatable, intent(out) :: ids(:)
    integer, intent(in), optional :: level
    integer, intent(out), optional :: stat
    integer(c_int64_t), allocatable, target :: buf(:)
    integer(c_int64_t) :: n
    integer(c_int) :: lv
    lv = 0
    if (present(level)) lv = int(level, c_int)
    n = c_grid_cells(f%ptr, lv, c_null_ptr, 0_c_size_t)
    if (n < 0) then
      allocate (ids(0))
      call finish(-1_c_int, stat)
      return
    end if
    allocate (buf(max(n, 1_c_int64_t)))
    n = c_grid_cells(f%ptr, lv, c_loc(buf), int(size(buf), c_size_t))
    ids = int(buf(1:n), int64)
    call finish(0_c_int, stat)
  end subroutine gulfo_grid_cells

  !> An array's dtype code, number of dimensions, overview levels and named axes.
  subroutine gulfo_array_info(f, name, dtype, ndim, levels, n_axes, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name
    integer, intent(out), optional :: dtype, ndim, levels, n_axes
    integer, intent(out), optional :: stat
    integer(c_int) :: dt, nd, lv, na
    call finish(c_array_info(f%ptr, cstr(name), dt, nd, lv, na), stat)
    if (present(dtype)) dtype = int(dt)
    if (present(ndim)) ndim = int(nd)
    if (present(levels)) levels = int(lv)
    if (present(n_axes)) n_axes = int(na)
  end subroutine gulfo_array_info

  !> An array's shape at an overview level (default 0), in Fortran order.
  subroutine gulfo_array_shape(f, name, shape, level, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name
    integer(int64), allocatable, intent(out) :: shape(:)
    integer, intent(in), optional :: level
    integer, intent(out), optional :: stat
    integer(c_int) :: dt, nd, lv, na, rc
    integer(c_int64_t), allocatable :: cs(:)
    integer :: i
    rc = c_array_info(f%ptr, cstr(name), dt, nd, lv, na)
    if (rc == 0) then
      allocate (cs(nd), shape(nd))
      lv = 0
      if (present(level)) lv = int(level, c_int)
      rc = c_array_shape(f%ptr, cstr(name), lv, cs)
      do i = 1, int(nd)
        shape(i) = cs(int(nd) + 1 - i)
      end do
    end if
    call finish(rc, stat)
  end subroutine gulfo_array_shape


  ! --- analyses -----------------------------------------------------------------------------

  !> Build the analysis in a .gulfo-analysis.yaml or .json file. library: a library's
  !> gulfo-library.json, where dataset ids are looked up; params: a JSON object of parameter
  !> values; grids: as for gulfo_open (by default the library).
  subroutine gulfo_analysis_open(a, path, library, params, grids, stat)
    type(gulfo_analysis), intent(out) :: a
    character(*), intent(in) :: path
    character(*), intent(in), optional :: library, params, grids
    integer, intent(out), optional :: stat
    character(kind=c_char), allocatable, target :: l(:), p(:), g(:)
    type(c_ptr) :: lp, pp, gp
    lp = c_null_ptr
    pp = c_null_ptr
    gp = c_null_ptr
    if (present(library)) then
      l = cstr(library)
      lp = c_loc(l)
    end if
    if (present(params)) then
      p = cstr(params)
      pp = c_loc(p)
    end if
    if (present(grids)) then
      g = cstr(grids)
      gp = c_loc(g)
    end if
    call finish(c_analysis_open(cstr(path), lp, pp, gp, a%ptr), stat)
  end subroutine gulfo_analysis_open

  !> Build the analysis with dataset id in the library (its gulfo-library.json).
  subroutine gulfo_analysis_open_id(a, library, id, params, grids, stat)
    type(gulfo_analysis), intent(out) :: a
    character(*), intent(in) :: library, id
    character(*), intent(in), optional :: params, grids
    integer, intent(out), optional :: stat
    character(kind=c_char), allocatable, target :: p(:), g(:)
    type(c_ptr) :: pp, gp
    pp = c_null_ptr
    gp = c_null_ptr
    if (present(params)) then
      p = cstr(params)
      pp = c_loc(p)
    end if
    if (present(grids)) then
      g = cstr(grids)
      gp = c_loc(g)
    end if
    call finish(c_analysis_open_id(cstr(library), cstr(id), pp, gp, a%ptr), stat)
  end subroutine gulfo_analysis_open_id

  !> Free the analysis.
  subroutine gulfo_analysis_close(a)
    type(gulfo_analysis), intent(inout) :: a
    call c_analysis_close(a%ptr)
    a%ptr = c_null_ptr
  end subroutine gulfo_analysis_close

  !> The analysis as JSON (see gulfo.h).
  function gulfo_analysis_info_json(a) result(s)
    type(gulfo_analysis), intent(in) :: a
    character(len=:), allocatable :: s
    character(kind=c_char), allocatable, target :: buf(:)
    integer(c_int64_t) :: n
    n = c_analysis_info_json(a%ptr, c_null_ptr, 0_c_size_t)
    if (n < 0) then
      s = ''
      return
    end if
    allocate (buf(n + 1))
    n = c_analysis_info_json(a%ptr, c_loc(buf), int(n + 1, c_size_t))
    s = fstr(buf, int(n))
  end function gulfo_analysis_info_json

  !> An output's catalog as JSON.
  function gulfo_analysis_catalog_json(a, name) result(s)
    type(gulfo_analysis), intent(in) :: a
    character(*), intent(in) :: name
    character(len=:), allocatable :: s
    character(kind=c_char), allocatable, target :: buf(:)
    integer(c_int64_t) :: n
    n = c_analysis_catalog_json(a%ptr, cstr(name), c_null_ptr, 0_c_size_t)
    if (n < 0) then
      s = ''
      return
    end if
    allocate (buf(n + 1))
    n = c_analysis_catalog_json(a%ptr, cstr(name), c_loc(buf), int(n + 1, c_size_t))
    s = fstr(buf, int(n))
  end function gulfo_analysis_catalog_json

  !> An output's dtype code, number of dimensions, overview levels and named axes.
  subroutine gulfo_analysis_output_info(a, name, dtype, ndim, levels, n_axes, stat)
    type(gulfo_analysis), intent(in) :: a
    character(*), intent(in) :: name
    integer, intent(out), optional :: dtype, ndim, levels, n_axes
    integer, intent(out), optional :: stat
    integer(c_int) :: dt, nd, lv, na, rc
    rc = c_analysis_output_info(a%ptr, cstr(name), dt, nd, lv, na)
    if (present(dtype)) dtype = int(dt)
    if (present(ndim)) ndim = int(nd)
    if (present(levels)) levels = int(lv)
    if (present(n_axes)) n_axes = int(na)
    call finish(rc, stat)
  end subroutine gulfo_analysis_output_info

  !> An output's shape at a level (default 0), in Fortran order.
  subroutine gulfo_analysis_shape(a, name, shape, level, stat)
    type(gulfo_analysis), intent(in) :: a
    character(*), intent(in) :: name
    integer(int64), allocatable, intent(out) :: shape(:)
    integer, intent(in), optional :: level
    integer, intent(out), optional :: stat
    integer(c_int) :: dt, nd, lv, na, rc
    integer(c_int64_t), allocatable :: cs(:)
    integer :: i
    rc = c_analysis_output_info(a%ptr, cstr(name), dt, nd, lv, na)
    if (rc == 0) then
      allocate (cs(nd), shape(nd))
      lv = 0
      if (present(level)) lv = int(level, c_int)
      rc = c_analysis_shape(a%ptr, cstr(name), lv, cs)
      do i = 1, int(nd)
        shape(i) = cs(int(nd) + 1 - i)
      end do
    end if
    call finish(rc, stat)
  end subroutine gulfo_analysis_shape

  !> Whether a read of an output at a level with prefer (default GULFO_EXACT) is exact.
  function gulfo_analysis_is_exact(a, name, level, prefer, stat) result(exact)
    type(gulfo_analysis), intent(in) :: a
    character(*), intent(in) :: name
    integer, intent(in) :: level
    integer, intent(in), optional :: prefer
    integer, intent(out), optional :: stat
    logical :: exact
    integer(c_int) :: rc, pf
    pf = GULFO_EXACT
    if (present(prefer)) pf = int(prefer, c_int)
    rc = c_analysis_is_exact(a%ptr, cstr(name), int(level, c_int), pf)
    exact = rc == 1
    call finish(min(rc, 0_c_int), stat)
  end function gulfo_analysis_is_exact

  !> Write every output to a new Gulfo file at path (default: the library's cache), which
  !> then serves exact reads.
  subroutine gulfo_analysis_materialize(a, path, stat)
    type(gulfo_analysis), intent(in) :: a
    character(*), intent(in), optional :: path
    integer, intent(out), optional :: stat
    character(kind=c_char), allocatable, target :: p(:)
    type(c_ptr) :: pp
    pp = c_null_ptr
    if (present(path)) then
      p = cstr(path)
      pp = c_loc(p)
    end if
    call finish(c_analysis_materialize(a%ptr, pp), stat)
  end subroutine gulfo_analysis_materialize

  !> Use the result materialized at path if it is fresh; returns whether it was.
  function gulfo_analysis_use_materialized(a, path, stat) result(fresh)
    type(gulfo_analysis), intent(in) :: a
    character(*), intent(in) :: path
    integer, intent(out), optional :: stat
    logical :: fresh
    integer(c_int) :: rc
    rc = c_analysis_use_materialized(a%ptr, cstr(path))
    fresh = rc == 1
    call finish(min(rc, 0_c_int), stat)
  end function gulfo_analysis_use_materialized

  subroutine aread_any(a, name, dtype, out, shp, start, level, prefer, stat)
    type(gulfo_analysis), intent(in) :: a
    character(*), intent(in) :: name
    integer, intent(in) :: dtype
    type(c_ptr), intent(in) :: out
    integer, intent(in) :: shp(:)
    integer(int64), intent(in), optional :: start(:)
    integer, intent(in), optional :: level, prefer
    integer, intent(out), optional :: stat
    integer(c_int64_t), allocatable :: cs(:), st(:)
    integer(c_int) :: lv, pf
    integer :: n, i
    n = size(shp)
    allocate (cs(n), st(n))
    do i = 1, n
      cs(n + 1 - i) = shp(i)
    end do
    call c_start(start, n, st)
    lv = 0
    if (present(level)) lv = int(level, c_int)
    pf = GULFO_EXACT
    if (present(prefer)) pf = int(prefer, c_int)
    call finish(c_analysis_read(a%ptr, cstr(name), lv, pf, int(dtype, c_int), st, cs, out), stat)
  end subroutine aread_any

  ! --- typed procedures ---------------------------------------------------------------------

  subroutine append_i1(f, name, catalog, data, first, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name, catalog
    integer(int8), intent(in), target, contiguous :: data(..)
    integer(int64), intent(out), optional :: first
    integer, intent(out), optional :: stat
    call append_any(f, name, catalog, GULFO_INT8, ptr_i1(data), first, stat)
  end subroutine append_i1

  subroutine append_i2(f, name, catalog, data, first, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name, catalog
    integer(int16), intent(in), target, contiguous :: data(..)
    integer(int64), intent(out), optional :: first
    integer, intent(out), optional :: stat
    call append_any(f, name, catalog, GULFO_INT16, ptr_i2(data), first, stat)
  end subroutine append_i2

  subroutine append_i4(f, name, catalog, data, first, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name, catalog
    integer(int32), intent(in), target, contiguous :: data(..)
    integer(int64), intent(out), optional :: first
    integer, intent(out), optional :: stat
    call append_any(f, name, catalog, GULFO_INT32, ptr_i4(data), first, stat)
  end subroutine append_i4

  subroutine append_i8(f, name, catalog, data, first, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name, catalog
    integer(int64), intent(in), target, contiguous :: data(..)
    integer(int64), intent(out), optional :: first
    integer, intent(out), optional :: stat
    call append_any(f, name, catalog, GULFO_INT64, ptr_i8(data), first, stat)
  end subroutine append_i8

  subroutine append_r4(f, name, catalog, data, first, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name, catalog
    real(real32), intent(in), target, contiguous :: data(..)
    integer(int64), intent(out), optional :: first
    integer, intent(out), optional :: stat
    call append_any(f, name, catalog, GULFO_FLOAT32, ptr_r4(data), first, stat)
  end subroutine append_r4

  subroutine append_r8(f, name, catalog, data, first, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name, catalog
    real(real64), intent(in), target, contiguous :: data(..)
    integer(int64), intent(out), optional :: first
    integer, intent(out), optional :: stat
    call append_any(f, name, catalog, GULFO_FLOAT64, ptr_r8(data), first, stat)
  end subroutine append_r8

  subroutine write_i1(f, name, data, start, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name
    integer(int8), intent(in), target, contiguous :: data(..)
    integer(int64), intent(in), optional :: start(:)
    integer, intent(out), optional :: stat
    call write_any(f, name, GULFO_INT8, ptr_i1(data), shape(data), start, stat)
  end subroutine write_i1

  subroutine write_i2(f, name, data, start, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name
    integer(int16), intent(in), target, contiguous :: data(..)
    integer(int64), intent(in), optional :: start(:)
    integer, intent(out), optional :: stat
    call write_any(f, name, GULFO_INT16, ptr_i2(data), shape(data), start, stat)
  end subroutine write_i2

  subroutine write_i4(f, name, data, start, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name
    integer(int32), intent(in), target, contiguous :: data(..)
    integer(int64), intent(in), optional :: start(:)
    integer, intent(out), optional :: stat
    call write_any(f, name, GULFO_INT32, ptr_i4(data), shape(data), start, stat)
  end subroutine write_i4

  subroutine write_i8(f, name, data, start, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name
    integer(int64), intent(in), target, contiguous :: data(..)
    integer(int64), intent(in), optional :: start(:)
    integer, intent(out), optional :: stat
    call write_any(f, name, GULFO_INT64, ptr_i8(data), shape(data), start, stat)
  end subroutine write_i8

  subroutine write_r4(f, name, data, start, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name
    real(real32), intent(in), target, contiguous :: data(..)
    integer(int64), intent(in), optional :: start(:)
    integer, intent(out), optional :: stat
    call write_any(f, name, GULFO_FLOAT32, ptr_r4(data), shape(data), start, stat)
  end subroutine write_r4

  subroutine write_r8(f, name, data, start, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name
    real(real64), intent(in), target, contiguous :: data(..)
    integer(int64), intent(in), optional :: start(:)
    integer, intent(out), optional :: stat
    call write_any(f, name, GULFO_FLOAT64, ptr_r8(data), shape(data), start, stat)
  end subroutine write_r8

  subroutine read_i1(f, name, out, start, level, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name
    integer(int8), intent(inout), target, contiguous :: out(..)
    integer(int64), intent(in), optional :: start(:)
    integer, intent(in), optional :: level
    integer, intent(out), optional :: stat
    call read_any(f, name, GULFO_INT8, ptr_i1(out), shape(out), start, level, stat)
  end subroutine read_i1

  subroutine read_i2(f, name, out, start, level, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name
    integer(int16), intent(inout), target, contiguous :: out(..)
    integer(int64), intent(in), optional :: start(:)
    integer, intent(in), optional :: level
    integer, intent(out), optional :: stat
    call read_any(f, name, GULFO_INT16, ptr_i2(out), shape(out), start, level, stat)
  end subroutine read_i2

  subroutine read_i4(f, name, out, start, level, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name
    integer(int32), intent(inout), target, contiguous :: out(..)
    integer(int64), intent(in), optional :: start(:)
    integer, intent(in), optional :: level
    integer, intent(out), optional :: stat
    call read_any(f, name, GULFO_INT32, ptr_i4(out), shape(out), start, level, stat)
  end subroutine read_i4

  subroutine read_i8(f, name, out, start, level, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name
    integer(int64), intent(inout), target, contiguous :: out(..)
    integer(int64), intent(in), optional :: start(:)
    integer, intent(in), optional :: level
    integer, intent(out), optional :: stat
    call read_any(f, name, GULFO_INT64, ptr_i8(out), shape(out), start, level, stat)
  end subroutine read_i8

  subroutine read_r4(f, name, out, start, level, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name
    real(real32), intent(inout), target, contiguous :: out(..)
    integer(int64), intent(in), optional :: start(:)
    integer, intent(in), optional :: level
    integer, intent(out), optional :: stat
    call read_any(f, name, GULFO_FLOAT32, ptr_r4(out), shape(out), start, level, stat)
  end subroutine read_r4

  subroutine read_r8(f, name, out, start, level, stat)
    type(gulfo_file), intent(in) :: f
    character(*), intent(in) :: name
    real(real64), intent(inout), target, contiguous :: out(..)
    integer(int64), intent(in), optional :: start(:)
    integer, intent(in), optional :: level
    integer, intent(out), optional :: stat
    call read_any(f, name, GULFO_FLOAT64, ptr_r8(out), shape(out), start, level, stat)
  end subroutine read_r8

  subroutine aread_i1(a, name, out, start, level, prefer, stat)
    type(gulfo_analysis), intent(in) :: a
    character(*), intent(in) :: name
    integer(int8), intent(inout), target, contiguous :: out(..)
    integer(int64), intent(in), optional :: start(:)
    integer, intent(in), optional :: level, prefer
    integer, intent(out), optional :: stat
    call aread_any(a, name, GULFO_INT8, ptr_i1(out), shape(out), start, level, prefer, stat)
  end subroutine aread_i1

  subroutine aread_i2(a, name, out, start, level, prefer, stat)
    type(gulfo_analysis), intent(in) :: a
    character(*), intent(in) :: name
    integer(int16), intent(inout), target, contiguous :: out(..)
    integer(int64), intent(in), optional :: start(:)
    integer, intent(in), optional :: level, prefer
    integer, intent(out), optional :: stat
    call aread_any(a, name, GULFO_INT16, ptr_i2(out), shape(out), start, level, prefer, stat)
  end subroutine aread_i2

  subroutine aread_i4(a, name, out, start, level, prefer, stat)
    type(gulfo_analysis), intent(in) :: a
    character(*), intent(in) :: name
    integer(int32), intent(inout), target, contiguous :: out(..)
    integer(int64), intent(in), optional :: start(:)
    integer, intent(in), optional :: level, prefer
    integer, intent(out), optional :: stat
    call aread_any(a, name, GULFO_INT32, ptr_i4(out), shape(out), start, level, prefer, stat)
  end subroutine aread_i4

  subroutine aread_i8(a, name, out, start, level, prefer, stat)
    type(gulfo_analysis), intent(in) :: a
    character(*), intent(in) :: name
    integer(int64), intent(inout), target, contiguous :: out(..)
    integer(int64), intent(in), optional :: start(:)
    integer, intent(in), optional :: level, prefer
    integer, intent(out), optional :: stat
    call aread_any(a, name, GULFO_INT64, ptr_i8(out), shape(out), start, level, prefer, stat)
  end subroutine aread_i8

  subroutine aread_r4(a, name, out, start, level, prefer, stat)
    type(gulfo_analysis), intent(in) :: a
    character(*), intent(in) :: name
    real(real32), intent(inout), target, contiguous :: out(..)
    integer(int64), intent(in), optional :: start(:)
    integer, intent(in), optional :: level, prefer
    integer, intent(out), optional :: stat
    call aread_any(a, name, GULFO_FLOAT32, ptr_r4(out), shape(out), start, level, prefer, stat)
  end subroutine aread_r4

  subroutine aread_r8(a, name, out, start, level, prefer, stat)
    type(gulfo_analysis), intent(in) :: a
    character(*), intent(in) :: name
    real(real64), intent(inout), target, contiguous :: out(..)
    integer(int64), intent(in), optional :: start(:)
    integer, intent(in), optional :: level, prefer
    integer, intent(out), optional :: stat
    call aread_any(a, name, GULFO_FLOAT64, ptr_r8(out), shape(out), start, level, prefer, stat)
  end subroutine aread_r8

  ! The address of contiguous data, or NULL when it is empty (c_loc needs nonzero size).

  function ptr_i1(x) result(p)
    integer(int8), intent(in), target, contiguous :: x(..)
    type(c_ptr) :: p
    p = c_null_ptr
    if (size(x) > 0) p = c_loc(x)
  end function ptr_i1

  function ptr_i2(x) result(p)
    integer(int16), intent(in), target, contiguous :: x(..)
    type(c_ptr) :: p
    p = c_null_ptr
    if (size(x) > 0) p = c_loc(x)
  end function ptr_i2

  function ptr_i4(x) result(p)
    integer(int32), intent(in), target, contiguous :: x(..)
    type(c_ptr) :: p
    p = c_null_ptr
    if (size(x) > 0) p = c_loc(x)
  end function ptr_i4

  function ptr_i8(x) result(p)
    integer(int64), intent(in), target, contiguous :: x(..)
    type(c_ptr) :: p
    p = c_null_ptr
    if (size(x) > 0) p = c_loc(x)
  end function ptr_i8

  function ptr_r4(x) result(p)
    real(real32), intent(in), target, contiguous :: x(..)
    type(c_ptr) :: p
    p = c_null_ptr
    if (size(x) > 0) p = c_loc(x)
  end function ptr_r4

  function ptr_r8(x) result(p)
    real(real64), intent(in), target, contiguous :: x(..)
    type(c_ptr) :: p
    p = c_null_ptr
    if (size(x) > 0) p = c_loc(x)
  end function ptr_r8

end module gulfo
