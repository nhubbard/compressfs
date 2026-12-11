/* SPDX-License-Identifier: GPL-2.0-only */
#define _GNU_SOURCE
#include <dirent.h>
#include <endian.h>
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <linux/blkpg.h>
#include <linux/loop.h>
#include <linux/fs.h>
#include <linux/fiemap.h>
#include <poll.h>
#include <stdint.h>
#include <stddef.h>
#include <stdbool.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <sys/sendfile.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/statvfs.h>
#include <sys/syscall.h>
#include <sys/sysmacros.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <sys/xattr.h>
#include <time.h>
#include <unistd.h>

#ifndef FS_IOC_GETFSUUID
struct fsuuid2 {
	uint8_t len;
	uint8_t uuid[16];
};
#define FS_IOC_GETFSUUID _IOR(0x15, 0, struct fsuuid2)
#endif

#ifndef RWF_NOAPPEND
#define RWF_NOAPPEND 0x00000020
#endif

#define CHUNK (128 * 1024)
#define LOOP "/dev/loop0"
#define ROOT "/mnt"

static void check(int ok, const char *what)
{
	if (!ok) {
		fprintf(stderr, "FAIL: %s (errno %d: %s)\n", what, errno, strerror(errno));
		exit(1);
	}
}

static int open_file(const char *path)
{
	int fd = open(path, O_RDONLY | O_CLOEXEC);

	check(fd >= 0, path);
	return fd;
}

static void load(const char *path, const char *args)
{
	char options[256];
	int fd = open_file(path);

	if (!strcmp(path, "/compressfs.ko")) {
		const char *level = getenv("compressfs_test_indexed_safety");

		if (getenv("COMPRESSFS_MOUNT_TRACE") && !*args)
			args = "dyndbg=+p";
		if (level) {
			int length = snprintf(options, sizeof(options), "%s indexed_safety_level=%s",
					      args, level);

			check(length >= 0 && (size_t)length < sizeof(options), "module options fit");
			args = options;
		}
	}
	check(syscall(SYS_finit_module, fd, args, 0) == 0, path);
	close(fd);
}

static int attach(const char *image, int writable)
{
	char path[128];
	struct loop_config config = { .info.lo_flags = writable ? 0 : LO_FLAGS_READ_ONLY };
	int flags = writable ? O_RDWR : O_RDONLY;
	int loop = open(LOOP, flags | O_CLOEXEC);
	int fd;

	snprintf(path, sizeof(path), "/fixtures/%s", image);
	check(loop >= 0, "open loop");
	fd = open(path, flags | O_CLOEXEC);
	check(fd >= 0, path);
	config.fd = fd;
	check(ioctl(loop, LOOP_CONFIGURE, &config) == 0, image);
	close(fd);
	return loop;
}

static void detach(int loop)
{
	check(ioctl(loop, LOOP_CLR_FD, 0) == 0, "detach loop");
	close(loop);
}

static void reject_mount(const char *name, unsigned long flags, int error)
{
	int loop = attach(name, !(flags & MS_RDONLY));

	check(mount(LOOP, ROOT, "compressfs", flags, NULL) < 0 && errno == error, name);
	detach(loop);
}

static void reject_read(const char *name, off_t offset, off_t intact)
{
	int loop = attach(name, 0);
	char buf, expected;
	int fd, source;

	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0, name);
	fd = open_file(ROOT "/sample");
	source = open_file("/fixtures/expected");
	check(pread(source, &expected, 1, intact) == 1, "intact fixture offset");
	close(source);
	check(pread(fd, &buf, 1, offset) == -1 && errno == EIO, name);
	check(pread(fd, &buf, 1, intact) == 1 && buf == expected, "intact chunk after EIO");
	check(pread(fd, &buf, 1, offset) == -1 && errno == EIO, "retry corrupt chunk");
	close(fd);
	check(umount(ROOT) == 0, name);
	detach(loop);
}

static void list(const char *path, unsigned int wanted)
{
	DIR *dir = opendir(path);
	struct dirent *entry;
	unsigned int seen = 0;

	check(dir != NULL, path);
	errno = 0;
	while ((entry = readdir(dir))) {
		unsigned int bit;

		if (!strcmp(entry->d_name, "."))
			bit = 1;
		else if (!strcmp(entry->d_name, ".."))
			bit = 2;
		else if (!strcmp(entry->d_name, "empty") && entry->d_type == DT_REG)
			bit = 4;
		else if (!strcmp(entry->d_name, "empty-dir") && entry->d_type == DT_DIR)
			bit = 8;
		else if (!strcmp(entry->d_name, "sample") && entry->d_type == DT_REG)
			bit = 16;
		else
			bit = 0;
		check(bit && !(seen & bit), "unexpected directory entry");
		seen |= bit;
	}
	check(errno == 0 && seen == wanted, path);
	closedir(dir);
}

static void check_window(int fd, const unsigned char *expected, size_t size,
			 size_t offset, size_t count)
{
	unsigned char data[8192];
	size_t actual = offset >= size ? 0 : size - offset;

	if (actual > count)
		actual = count;
	check(count <= sizeof(data), "pread test buffer");
	check(pread(fd, data, count, offset) == (ssize_t)actual, "pread length");
	check(!actual || memcmp(data, expected + offset, actual) == 0, "pread data");
}

static void random_reads(const char *path, const unsigned char *expected,
			 size_t size, uint32_t seed)
{
	int fd = open_file(path);

	check_window(fd, expected, size, CHUNK - 21, 8192);
	check_window(fd, expected, size, CHUNK * 2 - 1, 4097);
	check_window(fd, expected, size, size - 4, 512);
	check_window(fd, expected, size, size + 1, 512);
	for (int i = 0; i < 128; i++) {
		seed = seed * 1664525u + 1013904223u;
		check_window(fd, expected, size, seed % (size + 1), 3073);
	}
	close(fd);
}

static void concurrent_reads(const unsigned char *expected, size_t size,
			     const unsigned char *other)
{
	pid_t readers[4];

	for (size_t i = 0; i < sizeof(readers) / sizeof(readers[0]); i++) {
		readers[i] = fork();
		check(readers[i] >= 0, "fork");
		if (!readers[i]) {
			if (other && i % 2)
				random_reads(ROOT "/other", other, size, i + 1);
			else
				random_reads(ROOT "/sample", expected, size, i + 1);
			_exit(0);
		}
	}
	for (size_t i = 0; i < sizeof(readers) / sizeof(readers[0]); i++) {
		int status;

		check(waitpid(readers[i], &status, 0) == readers[i] &&
		      WIFEXITED(status) && WEXITSTATUS(status) == 0, "concurrent reads");
	}
}

static void verify_readahead(const unsigned char *expected, size_t size)
{
	size_t page = sysconf(_SC_PAGESIZE);
	off_t start = CHUNK - page;
	size_t length = 3 * page;
	unsigned char resident[3];
	int fd = open_file(ROOT "/sample");
	void *map;

	check(size >= start + length, "readahead range fits file");
	map = mmap(NULL, length, PROT_READ, MAP_PRIVATE, fd, start);
	check(map != MAP_FAILED, "map readahead probe");
	check(posix_fadvise(fd, start, length, POSIX_FADV_WILLNEED) == 0, "prefetch advice");
	check(mincore(map, length, resident) == 0, "prefetch residency");
	for (size_t i = 0; i < sizeof(resident); i++)
		check(resident[i] & 1, "requested folio was prefetched");
	check(memcmp(map, expected + start, length) == 0, "prefetched bytes across chunk boundary");
	check(munmap(map, length) == 0, "unmap readahead probe");
	close(fd);
}

static void verify_sample(const unsigned char *expected, size_t size, unsigned int crc)
{
	int fd = open_file(ROOT "/sample");
	struct stat st;
	unsigned char buf[8192];
	ssize_t n;
	size_t pos = 0;
	uint32_t calculated = UINT32_MAX;
	const unsigned char *map;
	size_t page_size = sysconf(_SC_PAGESIZE);
	size_t mapped_size = (size + page_size - 1) / page_size * page_size;

	check(fstat(fd, &st) == 0 && S_ISREG(st.st_mode) &&
	      st.st_size == (off_t)size && (st.st_mode & 0777) == 0444 &&
	      st.st_uid == 0 && st.st_gid == 0 && st.st_mtime == 0 && st.st_nlink == 1 &&
	      st.st_blocks > 0 && st.st_blocks * 512 < (off_t)size, "file metadata");
	while ((n = read(fd, buf, sizeof(buf))) > 0) {
		check((size_t)n <= size - pos && memcmp(expected + pos, buf, n) == 0,
		      "sequential read data");
		for (ssize_t i = 0; i < n; i++) {
			calculated ^= buf[i];
			for (int bit = 0; bit < 8; bit++)
				calculated = (calculated >> 1) ^ (0xedb88320u & -(calculated & 1));
		}
		pos += n;
	}
	check(n == 0 && pos == size && ~calculated == crc, "sequential length and CRC32");
	map = mmap(NULL, mapped_size, PROT_READ, MAP_PRIVATE, fd, 0);
	check(map != MAP_FAILED && !memcmp(map, expected, size), "read-only mmap");
	for (size_t i = size; i < mapped_size; i++)
		check(map[i] == 0, "zero-filled EOF tail");
	check(munmap((void *)map, mapped_size) == 0, "munmap");
	close(fd);
}

static void verify_compression_attribute(int fd, bool compressed)
{
	struct statx info;

	check(syscall(SYS_statx, fd, "", AT_EMPTY_PATH, STATX_BASIC_STATS, &info) == 0 &&
	      (info.stx_attributes_mask & STATX_ATTR_COMPRESSED) &&
	      !!(info.stx_attributes & STATX_ATTR_COMPRESSED) == compressed,
	      "statx reports the file compression state");
}

static void verify_extent_attribute(int fd, uint32_t extents)
{
	struct fsxattr attrs;

	check(ioctl(fd, FS_IOC_FSGETXATTR, &attrs) == 0 && attrs.fsx_nextents == extents,
	      "filesystem attributes report the verified file extent count");
}

static void verify_paged_fiemap(int fd)
{
	struct fiemap *map = calloc(1, sizeof(*map) + 2 * sizeof(struct fiemap_extent));

	check(map != NULL, "allocate paged FIEMAP request");
	map->fm_length = UINT64_MAX;
	check(ioctl(fd, FS_IOC_FIEMAP, map) == 0 && map->fm_mapped_extents == 85,
	      "paged FIEMAP counts all mapped chunks");
	map->fm_start = 84 * CHUNK - 1;
	map->fm_extent_count = 2;
	check(ioctl(fd, FS_IOC_FIEMAP, map) == 0 && map->fm_mapped_extents == 2 &&
	      map->fm_extents[0].fe_logical == 83 * CHUNK &&
	      (map->fm_extents[0].fe_flags & FIEMAP_EXTENT_ENCODED) &&
	      map->fm_extents[1].fe_logical == 84 * CHUNK && map->fm_extents[1].fe_length == 7 &&
	      (map->fm_extents[1].fe_flags & FIEMAP_EXTENT_LAST) &&
	      !(map->fm_extents[1].fe_flags & FIEMAP_EXTENT_ENCODED),
	      "paged FIEMAP reports a compressed chunk and the final raw tail");
	free(map);
}

static void verify_empty(void)
{
	struct statfs fs;
	struct stat st;
	char byte;
	int fd = open_file(ROOT "/empty");

	check(fstat(fd, &st) == 0 && S_ISREG(st.st_mode) && st.st_size == 0, "empty file stat");
	verify_compression_attribute(fd, false);
	check(read(fd, &byte, 1) == 0, "empty file read");
	close(fd);
	fd = open_file(ROOT "/sample");
	verify_compression_attribute(fd, true);
	struct fiemap *map = calloc(1, sizeof(*map) + sizeof(struct fiemap_extent));
	check(map && fstat(fd, &st) == 0 && st.st_size > CHUNK, "prepare v1 FIEMAP request");
	map->fm_length = UINT64_MAX;
	check(ioctl(fd, FS_IOC_FIEMAP, map) == 0 &&
	      map->fm_mapped_extents == (st.st_size + CHUNK - 1) / CHUNK,
	      "v1 FIEMAP counts packed frames");
	map->fm_start = CHUNK;
	map->fm_extent_count = 1;
	check(ioctl(fd, FS_IOC_FIEMAP, map) == 0 && map->fm_mapped_extents == 1 &&
	      map->fm_extents[0].fe_logical == CHUNK &&
	      (map->fm_extents[0].fe_flags & FIEMAP_EXTENT_ENCODED) &&
	      (map->fm_extents[0].fe_flags & FIEMAP_EXTENT_NOT_ALIGNED),
	      "v1 FIEMAP marks the packed mapping encoded and unaligned");
	free(map);
	close(fd);
	check(statfs(ROOT, &fs) == 0 && fs.f_bsize == 4096 && fs.f_blocks > 1 &&
	      fs.f_files == 4 && fs.f_bfree == 0 && fs.f_namelen == 63, "statfs");
	list(ROOT "/empty-dir", 3);
	check(stat(ROOT, &st) == 0 && S_ISDIR(st.st_mode) && st.st_nlink == 3, "root metadata");
	check(stat(ROOT "/empty-dir", &st) == 0 && S_ISDIR(st.st_mode) &&
	      st.st_nlink == 2, "empty directory metadata");
	check(stat(ROOT "/empty-dir/missing", &st) < 0 && errno == ENOENT, "empty child lookup");
	check(stat(ROOT "/missing", &st) < 0 && errno == ENOENT, "negative root lookup");
	check(open(ROOT "/sample", O_WRONLY) < 0 && errno == EROFS, "write rejection");
	check(mount(LOOP, ROOT, "compressfs", MS_REMOUNT, NULL) < 0 && errno == EROFS,
	      "read-write remount rejection");
}

static void verify_multiple_files(const unsigned char *sample, size_t size)
{
	struct stat source, a, b;
	int fd = open_file("/fixtures/expected-other");
	const unsigned char *other;
	int loop;

	check(fstat(fd, &source) == 0 && source.st_size == (off_t)size, "second fixture size");
	other = mmap(NULL, size, PROT_READ, MAP_PRIVATE, fd, 0);
	check(other != MAP_FAILED, "second fixture mmap");
	close(fd);

	loop = attach("multi-file", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0, "two-file mount");
	check(syscall(SYS_delete_module, "compressfs", O_NONBLOCK) < 0 && errno == EWOULDBLOCK,
	      "mounted filesystem pins its module");
	check(stat(ROOT "/sample", &a) == 0 && stat(ROOT "/other", &b) == 0 &&
	      a.st_ino != b.st_ino && a.st_size == b.st_size, "distinct inodes");
	concurrent_reads(sample, size, other);
	check(umount(ROOT) == 0, "two-file unmount");
	detach(loop);
	check(munmap((void *)other, size) == 0, "unmap second fixture");
}

#define STATS_XATTR "system.compressfs.stats"

static void verify_accounting_xattr_names(void)
{
	static const char root_names[] = STATS_XATTR "\0system.compressfs.io_stats";
	static const char file_names[] = STATS_XATTR;
	char names[128];

	check(listxattr(ROOT, NULL, 0) == sizeof(root_names), "query root accounting attribute names");
	check(listxattr(ROOT, names, sizeof(root_names) - 1) < 0 && errno == ERANGE,
	      "short accounting attribute list buffer is rejected");
	check(listxattr(ROOT, names, sizeof(names)) == sizeof(root_names) &&
	      !memcmp(names, root_names, sizeof(root_names)), "list both root accounting attributes");
	check(listxattr(ROOT "/sample", names, sizeof(names)) == sizeof(file_names) &&
	      !memcmp(names, file_names, sizeof(file_names)), "list regular file accounting attribute");
}

struct space_stats {
	unsigned int format, pending, frozen;
	unsigned long long sequence, logical, mapped, stored, allocated, raw, zstd, retained;
};

static struct space_stats space_stats(int fd)
{
	struct space_stats stats = {};
	char report[768];
	const char *retained;
	ssize_t len = fgetxattr(fd, STATS_XATTR, report, sizeof(report) - 1);

	check(len > 0 && (size_t)len < sizeof(report), "read statistics xattr");
	report[len] = 0;
	check(sscanf(report, "version=1\nformat=%u\nsequence=%llu\n"
		    "logical_bytes=%llu\nmapped_bytes=%llu\n"
		    "stored_bytes=%llu\nallocated_bytes=%llu\n"
		    "raw_extents=%llu\nzstd_extents=%llu\n"
		    "pending=%u\nfrozen=%u\n",
		    &stats.format, &stats.sequence, &stats.logical, &stats.mapped,
		    &stats.stored, &stats.allocated, &stats.raw, &stats.zstd,
		    &stats.pending, &stats.frozen) == 10, "parse statistics report");
	retained = strstr(report, "\nretained_only_bytes=");
	if (retained)
		check(sscanf(retained, "\nretained_only_bytes=%llu", &stats.retained) == 1,
		      "parse retained payload bytes");
	return stats;
}

static unsigned long long metric_value(const char *report, const char *key)
{
	const char *line, *next;
	size_t name_len = strlen(key);

	for (line = report; (next = strchr(line, '\n')); line = next + 1) {
		if ((size_t)(next - line) > name_len && line[name_len] == '=' &&
		    !strncmp(line, key, name_len)) {
			char *end;
			unsigned long long value = strtoull(line + name_len + 1, &end, 10);

			check(end == next, "parse statistics value");
			return value;
		}
	}
	check(0, "find statistics field");
	return 0;
}

static unsigned long long report_metric(int fd, const char *attribute, const char *key)
{
	char report[4096];
	ssize_t len = fgetxattr(fd, attribute, report, sizeof(report) - 1);

	check(len > 0 && (size_t)len < sizeof(report), "read statistics report");
	report[len] = 0;
	check(!strncmp(report, "version=1\n", 10), "statistics report version");
	return metric_value(report, key);
}

static unsigned long long io_metric(int root, const char *key)
{
	return report_metric(root, "system.compressfs.io_stats", key);
}

static void verify_capacity_report(unsigned long long filesystem, unsigned long long backing)
{
	int root = open_file(ROOT);

	check(report_metric(root, STATS_XATTR, "filesystem_bytes") == filesystem &&
	      report_metric(root, STATS_XATTR, "backing_device_bytes") == backing &&
	      report_metric(root, STATS_XATTR, "growable_bytes") == backing - filesystem,
	      "capacity accounting matches volume geometry");
	close(root);
}

static void verify_statfs_uuid(int fd)
{
	struct fsuuid2 uuid;
	struct statfs space;
	uint64_t folded = 0;

	check(ioctl(fd, FS_IOC_GETFSUUID, &uuid) == 0 && uuid.len == 16,
	      "read UUID for statfs identity");
	for (unsigned int i = 0; i < 8; i++)
		folded |= (uint64_t)(uuid.uuid[i] ^ uuid.uuid[i + 8]) << (i * 8);
	check(fstatfs(fd, &space) == 0 && (uint32_t)space.f_fsid.__val[0] == (uint32_t)folded &&
	      (uint32_t)space.f_fsid.__val[1] == (uint32_t)(folded >> 32),
	      "statfs identity folds the checkpoint UUID");
}

static void verify_v2_uuid(int root)
{
	static const unsigned char expected[] = {
		0x9b, 0xed, 0x37, 0x14, 0xe9, 0x09, 0x42, 0x10,
		0xba, 0x32, 0x9a, 0x1c, 0x28, 0x59, 0x87, 0x6f,
	};
	struct fsuuid2 uuid;

	check(ioctl(root, FS_IOC_GETFSUUID, &uuid) == 0 &&
	      uuid.len == sizeof(expected) && !memcmp(uuid.uuid, expected, sizeof(expected)),
	      "filesystem UUID ioctl reports the checkpoint UUID");
	verify_statfs_uuid(root);
	check(report_metric(root, STATS_XATTR, "volume_uuid_hi") == UINT64_C(0x9bed3714e9094210) &&
	      report_metric(root, STATS_XATTR, "volume_uuid_lo") == UINT64_C(0xba329a1c2859876f),
	      "statistics identify the checkpoint volume");
	check(!report_metric(root, STATS_XATTR, "checkpoint_error") &&
	      !report_metric(root, STATS_XATTR, "checkpoint_error_stage"),
	      "healthy mount reports no checkpoint error");
}

static void verify_v2(const char *name, const char *fixture, size_t tail_mapped, int degraded)
{
	int loop = attach(name, 0);
	int source = open_file(fixture);
	struct stat st, source_st;
	const unsigned char *expected;
	size_t size;
	int fd, root;
	struct space_stats stats, total;
	char small;

	check(fstat(source, &source_st) == 0 && source_st.st_size > CHUNK * 2,
	      "v2 fixture size");
	size = source_st.st_size;
	expected = mmap(NULL, size, PROT_READ, MAP_PRIVATE, source, 0);
	check(expected != MAP_FAILED, "v2 fixture mmap");
	close(source);

	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "pair_readahead") == 0, name);
	list(ROOT, 23);
	fd = open_file(ROOT "/sample");
	check(fstat(fd, &st) == 0 && st.st_size == source_st.st_size &&
	      st.st_mtime > 0 && st.st_blocks == 16, "v2 file metadata");
	struct fiemap *map = calloc(1, sizeof(*map) + 2 * sizeof(struct fiemap_extent));
	check(map != NULL, "allocate fixed-table FIEMAP request");
	map->fm_length = UINT64_MAX;
	map->fm_extent_count = 2;
	check(ioctl(fd, FS_IOC_FIEMAP, map) == 0 && map->fm_mapped_extents == 2 &&
	      map->fm_extents[0].fe_logical == 0 && map->fm_extents[0].fe_length == CHUNK &&
	      (map->fm_extents[0].fe_flags & FIEMAP_EXTENT_ENCODED) &&
	      map->fm_extents[1].fe_logical == 2 * CHUNK &&
	      map->fm_extents[1].fe_length == tail_mapped &&
	      (map->fm_extents[1].fe_flags & FIEMAP_EXTENT_LAST) &&
	      !(map->fm_extents[1].fe_flags & FIEMAP_EXTENT_ENCODED),
	      "fixed-table FIEMAP skips the hole and reports the visible tail");
	free(map);
	stats = space_stats(fd);
	root = open_file(ROOT);
	verify_v2_uuid(root);
	total = space_stats(root);
	check(report_metric(root, STATS_XATTR, "checkpoint_roots") == (degraded ? 1U : 2U) &&
	      report_metric(root, STATS_XATTR, "checkpoint_degraded") == (unsigned int)degraded,
	      "report valid checkpoint count and fallback state");
	check(fgetxattr(root, STATS_XATTR, &small, 1) < 0 && errno == ERANGE,
	      "short statistics xattr buffer");
	check(posix_fadvise(fd, 0, 0, POSIX_FADV_RANDOM) == 0, "disable speculative reads");
	check_window(fd, expected, size, 0, 1);
	check_window(fd, expected, size, 4096, 1);
	check_window(fd, expected, size, 0, 1);
	check(io_metric(root, "chunk_cache_misses") == 1 &&
	      io_metric(root, "chunk_cache_hits") == 1 &&
	      io_metric(root, "decode_attempts") == 1 &&
	      io_metric(root, "decode_input_bytes") > 0 &&
	      io_metric(root, "decode_ns") > 0 && !io_metric(root, "decode_errors"),
	      "decode once for two cold pages, then serve a warm page");
	check(posix_fadvise(fd, CHUNK - 4096, 8192, POSIX_FADV_WILLNEED) == 0 &&
	      !io_metric(root, "readahead_pairs"), "checkpoint readahead skips a sparse chunk");
	close(root);
	check(stats.format == 2 && stats.logical == size && stats.mapped == CHUNK + tail_mapped &&
	      stats.stored < stats.allocated && stats.allocated == 8192 &&
	      stats.raw == 1 && stats.zstd == 1 && !stats.pending && !stats.frozen,
	      "v2 sparse compressed accounting");
	check(total.logical == stats.logical && total.stored == stats.stored &&
	      total.sequence == stats.sequence, "v2 mount aggregates");
	check(lseek(fd, 10, SEEK_DATA) == 10 && lseek(fd, 10, SEEK_HOLE) == CHUNK,
	      "seek through first mapped extent");
	check(lseek(fd, CHUNK + 1, SEEK_HOLE) == CHUNK + 1 &&
	      lseek(fd, CHUNK + 1, SEEK_DATA) == 2 * CHUNK, "seek across sparse chunk");
	check(lseek(fd, 2 * CHUNK, SEEK_HOLE) == (off_t)(2 * CHUNK + tail_mapped),
	      "seek uses clipped visible prefix");
	check(lseek(fd, size, SEEK_HOLE) < 0 && errno == ENXIO, "seek past implicit EOF hole");
	if (size > 2 * CHUNK + tail_mapped)
		check(lseek(fd, 2 * CHUNK + tail_mapped, SEEK_DATA) < 0 && errno == ENXIO,
		      "trailing hole has no mapped data");
	concurrent_reads(expected, size, NULL);
	for (size_t offset = 0; offset < size; offset += 4093)
		check_window(fd, expected, size, offset, 4099);
	check_window(fd, expected, size, CHUNK - 11, 41);
	check_window(fd, expected, size, 2 * CHUNK - 11, 150);
	close(fd);

	fd = open_file(ROOT "/empty");
	check(fstat(fd, &st) == 0 && st.st_size == 0, "v2 empty inode");
	check(lseek(fd, 0, SEEK_DATA) < 0 && errno == ENXIO &&
	      lseek(fd, 0, SEEK_HOLE) < 0 && errno == ENXIO, "empty-file sparse seeks");
	stats = space_stats(fd);
	check(!stats.logical && !stats.mapped && !stats.stored && !stats.zstd,
	      "v2 empty-file accounting");
	close(fd);
	check(umount(ROOT) == 0, "v2 unmount");
	detach(loop);
	check(munmap((void *)expected, size) == 0, "v2 fixture munmap");
}

static void expect_offline_check(const char *device, const char *option,
				 const char *output, int expected);

static void verify_v2_conflict_copy(void)
{
	struct stat st;
	const char expected[] = "tail data should be clipped";
	char actual[sizeof(expected) - 1];
	int loop = attach("v2-overlapping-roots", 1);

	expect_offline_check(LOOP, "--repair-in-place", NULL, 4);
	expect_offline_check(LOOP, "--repair-copy", "/fixtures/v2-conflict-copy", 1);
	expect_offline_check(LOOP, "-n", NULL, 4);
	detach(loop);

	loop = attach("v2-conflict-copy", 1);
	expect_offline_check(LOOP, "-n", NULL, 0);
	check(mount(LOOP, ROOT, "compressfs", 0, NULL) == 0,
	      "mount fixed-table conflict recovery copy writable");
	int fd = open_file(ROOT "/sample");

	check(fstat(fd, &st) == 0 && st.st_size == 2 * CHUNK + 17 + sizeof(actual) &&
	      pread(fd, actual, sizeof(actual), 2 * CHUNK + 17) == sizeof(actual) &&
	      !memcmp(actual, expected, sizeof(actual)),
	      "recover the newest fixed-table data from conflicting allocations");
	close(fd);
	check(umount(ROOT) == 0, "unmount fixed-table conflict recovery copy");
	detach(loop);
	puts("VM: fixed-table copy repair preserved the conflicting source");
}

static void verify_v2_faults(void)
{
	int loop = attach("v2-bad-payload", 0);
	int fd;
	char byte;

	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0, "v2 corrupt payload mount");
	fd = open_file(ROOT "/sample");
	check(pread(fd, &byte, 1, 0) < 0 && errno == EIO, "v2 corrupt payload read");
	int root = open_file(ROOT);

	check(io_metric(root, "payload_crc_errors") > 0, "payload checksum failure counted");
	close(root);
	check(pread(fd, &byte, 1, 2 * CHUNK + 17) == 1 && byte == 't', "v2 intact extent");
	close(fd);
	check(umount(ROOT) == 0, "v2 corrupt payload unmount");
	detach(loop);
	loop = attach("v2-salvaged", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0, "mount salvage copy");
	fd = open_file(ROOT "/sample");
	check(space_stats(fd).logical == 2 * CHUNK + 100 &&
	      lseek(fd, 0, SEEK_DATA) == 2 * CHUNK &&
	      pread(fd, &byte, 1, 0) == 1 && byte == 0,
	      "salvage preserves size and exposes missing payload as a hole");
	check(pread(fd, &byte, 1, 2 * CHUNK + 17) == 1 && byte == 't', "salvage retains readable data");
	close(fd);
	check(umount(ROOT) == 0, "unmount salvage copy");
	detach(loop);
	reject_mount("v2-no-valid-root", MS_RDONLY, EUCLEAN);
	reject_mount("v2-conflicting-uuid", MS_RDONLY, EUCLEAN);
	reject_mount("v2-conflicting-format", MS_RDONLY, EUCLEAN);
	reject_mount("v2-conflicting-format", 0, EUCLEAN);
	reject_mount("v2-conflicting-format-short", MS_RDONLY, EUCLEAN);
	reject_mount("v2-conflicting-format-short", 0, EUCLEAN);
	reject_mount("v2-conflicting-unknown-indexed-0", MS_RDONLY, EUCLEAN);
	reject_mount("v2-conflicting-unknown-indexed-0", 0, EUCLEAN);
	reject_mount("v2-conflicting-unknown-indexed-1", MS_RDONLY, EUCLEAN);
	reject_mount("v2-conflicting-unknown-indexed-1", 0, EUCLEAN);
	reject_mount("v2-overlapping-roots", MS_RDONLY, EUCLEAN);
}

static void race_readahead(int writer, unsigned char *expected, size_t size)
{
	const off_t offset = CHUNK - 2;
	int ready[2], status;
	pid_t child;
	char byte;

	check(pipe(ready) == 0, "readahead race pipe");
	child = fork();
	check(child >= 0, "fork explicit readahead");
	if (!child) {
		int fd = open_file(ROOT "/sample");

		close(ready[0]);
		check(write(ready[1], "r", 1) == 1, "readahead race ready");
		close(ready[1]);
		for (int i = 0; i < 80; i++) {
			struct space_stats stats;
			struct statfs fs;
			struct stat st;

			check(fstat(fd, &st) == 0 && st.st_size == (off_t)size,
			      "getattr remains coherent during overwrite");
			check(posix_fadvise(fd, offset - 4096, 8192, POSIX_FADV_WILLNEED) == 0,
			      "readahead concurrent with write");
			stats = space_stats(fd);
			check(stats.logical == size && stats.mapped <= size && !stats.frozen,
			      "accounting remains coherent during overwrite");
			check(fstatfs(fd, &fs) == 0 && fs.f_bavail <= fs.f_blocks,
			      "filesystem space during overwrite");
			check(lseek(fd, 0, SEEK_DATA) == 0, "sparse seek during overwrite");
			usleep(2000);
		}
		close(fd);
		_exit(0);
	}
	close(ready[1]);
	check(read(ready[0], &byte, 1) == 1, "wait for explicit readahead");
	close(ready[0]);
	for (int i = 0; i < 24; i++) {
		unsigned char bytes[6];

		memset(bytes, i + 'a', sizeof(bytes));
		check(pwrite(writer, bytes, sizeof(bytes), offset) == sizeof(bytes), "overwrite prefetched range");
		memcpy(expected + offset, bytes, sizeof(bytes));
		check_window(writer, expected, size, offset - 2, 14);
	}
	check(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0,
	      "explicit readahead child completed");
}

static void verify_nowait_read(int fd, int root, off_t offset, unsigned char expected)
{
	unsigned char byte, edge, pair[2] = { 0, 0xa5 };
	long page = sysconf(_SC_PAGESIZE);
	struct iovec iov = { .iov_base = &byte, .iov_len = 1 };
	unsigned long long windows = io_metric(root, "read_windows");

	check(posix_fadvise(fd, 0, 0, POSIX_FADV_RANDOM) == 0, "isolate NOWAIT read");
	check(preadv2(fd, &iov, 1, offset, RWF_NOWAIT) < 0 && errno == EAGAIN &&
	      io_metric(root, "read_windows") == windows, "cold NOWAIT read does no backing I/O");
	check(pread(fd, &byte, 1, offset) == 1 && byte == expected, "populate NOWAIT page");
	windows = io_metric(root, "read_windows");
	check(preadv2(fd, &iov, 1, offset, RWF_NOWAIT) == 1 && byte == expected &&
	      io_metric(root, "read_windows") == windows, "resident NOWAIT read uses page cache");
	check(page > 0 && offset % page == 0, "NOWAIT test offset is page aligned");
	check(pread(fd, &edge, 1, offset + page - 1) == 1 &&
	      io_metric(root, "read_windows") == windows, "read last byte of the resident page");
	iov.iov_base = pair;
	iov.iov_len = sizeof(pair);
	check(preadv2(fd, &iov, 1, offset + page - 1, RWF_NOWAIT) == 1 &&
	      pair[0] == edge && pair[1] == 0xa5 && io_metric(root, "read_windows") == windows,
	      "NOWAIT returns the resident prefix without waiting for the cold page");
}

static void verify_v2_writes(const char *image, const char *options)
{
	int loop = attach(image, 1);
	int source = open_file("/fixtures/v2-expected");
	struct stat st;
	size_t size, capacity = 2 * CHUNK + 211;
	unsigned char *expected = calloc(capacity, 1);
	const char patch[] = "overwritten across chunks";
	const off_t patch_at = CHUNK - 5;
	char byte;
	int fd;

	check(expected && fstat(source, &st) == 0, "writable fixture stat");
	size = st.st_size;
	check(read(source, expected, size) == (ssize_t)size, "writable fixture data");
	close(source);
	check(mount(LOOP, ROOT, "compressfs", 0, options) == 0, "native v2 writable mount");
	fd = open(ROOT "/sample", O_RDWR | (options ? 0 : O_SYNC));
	check(fd >= 0, "open writable file");
	int root = open_file(ROOT);
	int other = open(ROOT "/empty", O_RDWR);
	unsigned long long decodes;

	check(other >= 0 && posix_fadvise(fd, 0, 0, POSIX_FADV_RANDOM) == 0,
	      "prepare isolated chunk-cache test");
	verify_nowait_read(fd, root, 0, expected[0]);
	decodes = io_metric(root, "decode_attempts");
	check(decodes == 1 && pwrite(other, "X", 1, 0) == 1 && fsync(other) == 0,
	      "commit unrelated file after caching a compressed chunk");
	check_window(fd, expected, size, 4096, 1);
	check(io_metric(root, "decode_attempts") == decodes,
	      "unrelated checkpoint preserves decoded allocation");
	unsigned long long windows = io_metric(root, "read_windows");
	unsigned long long sequence = space_stats(root).sequence;

	check(pwrite(other, "Y", 1, 0) == 1, "replace a short allocation");
	if (options) {
		struct fiemap map = { .fm_length = UINT64_MAX, .fm_flags = FIEMAP_FLAG_SYNC };
		check(ioctl(other, FS_IOC_FIEMAP, &map) == 0 && map.fm_mapped_extents == 1 &&
		      space_stats(root).sequence > sequence,
		      "FIEMAP sync publishes a queued fixed-table write before reporting it");
		struct space_stats stats = space_stats(root);

		for (int attempt = 0; stats.sequence == sequence && attempt < 200; attempt++) {
			usleep(10000);
			stats = space_stats(root);
		}
		check(stats.sequence == sequence + 1 && !stats.pending,
		      "idle deferred write publishes without a sync call");
	}
	check(fsync(other) == 0 && io_metric(root, "read_windows") == windows,
	      "replacing a short allocation does not read overwritten bytes");
	check_window(other, (const unsigned char *)"Y", 1, 0, 1);
	close(other);
	check(posix_fadvise(fd, 0, 0, POSIX_FADV_DONTNEED) == 0 &&
	      posix_fadvise(fd, 0, 0, POSIX_FADV_SEQUENTIAL) == 0,
	      "prepare cold sequential reads before overwrite");
	for (size_t offset = 0; offset < size; offset += 8192)
		check_window(fd, expected, size, offset, 8192);
	printf("VM: %llu large read folios filled before %s overwrite\n",
	       io_metric(root, "large_read_folios"), options ? "deferred" : "synchronous");
	close(root);
	const volatile unsigned char *mapped =
		mmap(NULL, 3 * CHUNK, PROT_READ, MAP_PRIVATE, fd, 0);
	volatile unsigned char *private =
		mmap(NULL, 3 * CHUNK, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);

	const volatile unsigned char *shared =
		mmap(NULL, 3 * CHUNK, PROT_READ, MAP_SHARED, fd, 0);

	check(mapped != MAP_FAILED && private != MAP_FAILED && shared != MAP_FAILED,
	      "private and read-only shared mappings on writable mount");
	check(mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0) == MAP_FAILED,
	      "shared writable mapping refused");
	check(mapped[patch_at] == expected[patch_at] && shared[patch_at] == expected[patch_at],
	      "read original mapped data");
	private[2 * CHUNK] = 'C';
	int queued[2];
	off_t splice_offset = patch_at;
	unsigned char before[sizeof(patch)], received[sizeof(patch)];

	memcpy(before, expected + patch_at, sizeof(before));
	check(pipe(queued) == 0, "create file splice pipe");
	check(splice(fd, &splice_offset, queued[1], NULL, sizeof(before), 0) == sizeof(before) &&
	      splice_offset == patch_at + sizeof(before), "splice across a compression chunk boundary");
	check_window(fd, expected, size, patch_at, sizeof(patch));
	int incoming[2];
	off_t write_offset = patch_at;

	check(pipe(incoming) == 0 && write(incoming[1], patch, sizeof(patch)) == sizeof(patch),
	      "queue data for a checkpointed splice write");
	check(splice(incoming[0], NULL, fd, &write_offset, sizeof(patch), 0) == sizeof(patch) &&
	      write_offset == patch_at + sizeof(patch), "splice write spans a chunk boundary");
	close(incoming[0]);
	close(incoming[1]);
	memcpy(expected + patch_at, patch, sizeof(patch));
	check(read(queued[0], received, sizeof(received)) == sizeof(received) &&
	      !memcmp(received, before, sizeof(before)), "queued splice bytes survive an overwrite");
	close(queued[0]);
	close(queued[1]);

	int output = memfd_create("sendfile-output", MFD_CLOEXEC);
	off_t send_offset = patch_at;

	check(output >= 0 && sendfile(output, fd, &send_offset, sizeof(patch)) == sizeof(patch) &&
	      send_offset == patch_at + sizeof(patch), "sendfile reads the updated view");
	check_window(output, expected + patch_at, sizeof(patch), 0, sizeof(patch));
	send_offset = size;
	check(sendfile(output, fd, &send_offset, sizeof(patch)) == 0 && send_offset == (off_t)size,
	      "sendfile stops at logical EOF");
	close(output);

	int copy = open(ROOT "/empty", O_RDWR);
	off_t copy_in = patch_at, copy_out = patch_at;

	check(copy >= 0 && copy_file_range(fd, &copy_in, copy, &copy_out, sizeof(patch), 0) ==
	      sizeof(patch) && copy_in == patch_at + sizeof(patch) && copy_out == copy_in,
	      "copy_file_range copies across chunk boundaries");
	unsigned char copy_bytes[sizeof(patch)];

	check(pread(copy, copy_bytes, sizeof(copy_bytes), patch_at) == sizeof(copy_bytes) &&
	      !memcmp(copy_bytes, patch, sizeof(patch)), "range copy sees staged source bytes");
	check(fsync(copy) == 0, "sync range copy");
	close(copy);
	copy_in = patch_at;
	copy_out = patch_at + 1;
	check(copy_file_range(fd, &copy_in, fd, &copy_out, sizeof(patch), 0) < 0 &&
	      errno == EINVAL && copy_in == patch_at && copy_out == patch_at + 1,
	      "reject overlapping same-file range copy");

	check(mapped[patch_at] == expected[patch_at] &&
	      mapped[CHUNK] == expected[CHUNK], "mapped reads see committed or staged overwrite");
	check(shared[patch_at] == expected[patch_at] && shared[CHUNK] == expected[CHUNK],
	      "existing read-only shared mapping sees the overwrite");
	check(private[2 * CHUNK] == 'C' && mapped[2 * CHUNK] == expected[2 * CHUNK],
	      "private COW stays isolated");
	check_window(fd, expected, size, patch_at, sizeof(patch));

	check(ftruncate(fd, 2 * CHUNK + 20) == 0, "native truncate");
	check(mapped[2 * CHUNK + 20] == 0, "mapped tail zeroed on partial-page shrink");
	check(ftruncate(fd, 2 * CHUNK) == 0, "shrink away privately copied page");
	pid_t probe = fork();
	int probe_status;

	check(probe >= 0, "fork past-EOF mmap probe");
	if (!probe)
		_exit(private[2 * CHUNK]);
	check(waitpid(probe, &probe_status, 0) == probe && WIFSIGNALED(probe_status) &&
	      WTERMSIG(probe_status) == SIGBUS, "private COW faults past truncated EOF");
	check(munmap((void *)private, 3 * CHUNK) == 0 &&
	      munmap((void *)mapped, 3 * CHUNK) == 0 &&
	      munmap((void *)shared, 3 * CHUNK) == 0, "unmap writable-mount views");
	check(pwrite(fd, expected + 2 * CHUNK, 20, 2 * CHUNK) == 20, "restore original file prefix");
	memset(expected + 2 * CHUNK + 20, 0, capacity - (2 * CHUNK + 20));
	check(ftruncate(fd, capacity - 2) == 0, "native sparse extension");
	check(fchmod(fd, 0600) < 0 && errno == EOPNOTSUPP, "unsupported mode change");
	check(fsync(fd) == 0 && fdatasync(fd) == 0, "native sync");
	concurrent_reads(expected, capacity - 2, NULL);
	close(fd);

	pid_t writers[2];
	for (size_t i = 0; i < 2; i++) {
		writers[i] = fork();
		check(writers[i] >= 0, "fork append writer");
		if (writers[i] == 0) {
			int out = open(ROOT "/sample", O_WRONLY | O_APPEND);
			char tag = 'A' + i;

			check(out >= 0 && write(out, &tag, 1) == 1, "serialized append");
			check(fsync(out) == 0, "append fsync");
			close(out);
			_exit(0);
		}
	}
	for (size_t i = 0; i < 2; i++) {
		int status;

		check(waitpid(writers[i], &status, 0) == writers[i] &&
		      WIFEXITED(status) && WEXITSTATUS(status) == 0, "append exit");
	}
	fd = open_file(ROOT "/sample");
	check(pread(fd, &byte, 1, capacity - 2) == 1 && (byte == 'A' || byte == 'B'),
	      "first append");
	expected[capacity - 2] = byte;
	expected[capacity - 1] = byte == 'A' ? 'B' : 'A';
	check_window(fd, expected, capacity, 2 * CHUNK, 250);
	close(fd);

	if (options) {
		fd = open(ROOT "/sample", O_RDWR);
		check(fd >= 0, "open buffered for freeze");
		race_readahead(fd, expected, capacity);
		uint64_t before_freeze = space_stats(fd).sequence;
		check(pwrite(fd, "freeze", 6, 2 * CHUNK + 40) == 6, "buffer before freeze");
		memcpy(expected + 2 * CHUNK + 40, "freeze", 6);
		check_window(fd, expected, capacity, 2 * CHUNK + 35, 20);
		check(ioctl(fd, FIFREEZE, 0) == 0, "freeze drains pending write");
		struct space_stats frozen = space_stats(fd);
		int ready[2], done[2], status;

		check(frozen.sequence == before_freeze + 1 && !frozen.pending &&
		      fsync(fd) == 0 && syncfs(fd) == 0,
		      "freeze publishes the pending write and allows sync of the committed view");
		check(pipe(ready) == 0 && pipe(done) == 0, "create frozen writer pipes");
		pid_t writer = fork();

		check(writer >= 0, "fork writer while filesystem is frozen");
		if (!writer) {
			close(ready[0]);
			close(done[0]);
			check(write(ready[1], "R", 1) == 1, "signal frozen writer start");
			check(pwrite(fd, "thaw", 4, 2 * CHUNK + 46) == 4, "writer resumes after thaw");
			check(write(done[1], "D", 1) == 1, "signal thawed writer completion");
			_exit(0);
		}
		close(ready[1]);
		close(done[1]);
		check(read(ready[0], &byte, 1) == 1 && byte == 'R', "wait for frozen writer start");
		close(ready[0]);
		struct pollfd completion = { .fd = done[0], .events = POLLIN };

		check(poll(&completion, 1, 100) == 0 &&
		      space_stats(fd).sequence == frozen.sequence, "frozen filesystem blocks new writes");
		check(ioctl(fd, FITHAW, 0) == 0, "thaw after writeback");
		check(read(done[0], &byte, 1) == 1 && byte == 'D' &&
		      waitpid(writer, &status, 0) == writer && WIFEXITED(status) && !WEXITSTATUS(status),
		      "thaw releases the waiting writer");
		close(done[0]);
		memcpy(expected + 2 * CHUNK + 46, "thaw", 4);
		check(pwrite(fd, "syncfs", 6, 2 * CHUNK + 50) == 6 && syncfs(fd) == 0,
		      "syncfs drains pending write");
		memcpy(expected + 2 * CHUNK + 50, "syncfs", 6);
		int sync_root = open_file(ROOT);
		uint64_t sync_sequence = space_stats(fd).sequence;
		unsigned long long queued = io_metric(sync_root, "writeback_starts");
		struct iovec flag_data = { .iov_base = "data", .iov_len = 4 };

		check(pwritev2(fd, &flag_data, 1, 2 * CHUNK + 70, RWF_DSYNC) == 4 &&
		      pwritev2(fd, &flag_data, 1, 2 * CHUNK + 74, RWF_SYNC) == 4,
		      "per-write sync flags complete on the writeback mount");
		struct space_stats synced = space_stats(fd);

		check(synced.sequence == sync_sequence + 2 && !synced.pending &&
		      io_metric(sync_root, "writeback_starts") == queued && close(sync_root) == 0,
		      "RWF_DSYNC and RWF_SYNC publish without deferred writeback");
		memcpy(expected + 2 * CHUNK + 70, "datadata", 8);
		check(pwrite(fd, "unmount", 7, 2 * CHUNK + 60) == 7, "buffer before unmount");
		memcpy(expected + 2 * CHUNK + 60, "unmount", 7);
		close(fd);
	}

	check(umount(ROOT) == 0, "writable unmount");
	detach(loop);
	loop = attach(image, 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0, "committed v2 remount");
	fd = open_file(ROOT "/sample");
	check(fstat(fd, &st) == 0 && st.st_size == (off_t)capacity, "durable v2 size");
	for (size_t offset = 0; offset < capacity; offset += 4093)
		check_window(fd, expected, capacity, offset, 4099);
	close(fd);
	copy = open_file(ROOT "/empty");
	check(pread(copy, copy_bytes, sizeof(copy_bytes), patch_at) == sizeof(copy_bytes) &&
	      !memcmp(copy_bytes, patch, sizeof(patch)), "range copy durable after remount");
	close(copy);
	check(umount(ROOT) == 0, "committed v2 unmount");
	detach(loop);
	free(expected);
}

static void verify_v2_space(const char *image, const char *options)
{
	struct statfs fs;
	int loop = attach(image, 1);
	int fd;
	char byte;

	check(mount(LOOP, ROOT, "compressfs", 0, options) == 0, "disk-full fixture mount");
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0, "disk-full fixture open");
	check(fstatfs(fd, &fs) == 0 && fs.f_bfree == 2, "two free data blocks");
	check(pwrite(fd, "old!", 4, 0) == 4 && pwrite(fd, "new!", 4, 0) == 4, "fill retained roots");
	check(fstatfs(fd, &fs) == 0 && fs.f_bavail == 0, "no free data blocks");
	check(pwrite(fd, "bad!", 4, 0) < 0 && errno == ENOSPC, "retained roots prevent reuse");
	int queued[2];
	off_t offset = 0;
	char rejected[4];

	check(pipe(queued) == 0 && write(queued[1], "bad!", 4) == 4, "queue disk-full write");
	check(splice(queued[0], NULL, fd, &offset, 4, 0) < 0 && errno == ENOSPC &&
	      offset == 0, "disk-full splice preserves file offset");
	check(read(queued[0], rejected, sizeof(rejected)) == sizeof(rejected) &&
	      !memcmp(rejected, "bad!", sizeof(rejected)), "disk-full splice preserves pipe data");
	close(queued[0]);
	close(queued[1]);
	check(pread(fd, &byte, 1, 0) == 1 && byte == 'n', "ENOSPC preserves committed data");
	check(ftruncate(fd, 1) == 0 && ftruncate(fd, 4) == 0, "metadata-only shrink at ENOSPC");
	check(pread(fd, &byte, 1, 1) == 1 && byte == 0, "discarded data stays hidden");
	check(pwrite(fd, "reused", 6, 0) == 6, "checkpoint rotation reclaims space");
	check(fsync(fd) == 0, "disk-full fixture sync");
	close(fd);
	check(umount(ROOT) == 0, "disk-full fixture unmount");
	detach(loop);
}

static void verify_online_recompression(void)
{
	int loop = attach("v2-online", 1);
	const size_t size = 8 * CHUNK;
	unsigned char *expected = malloc(size);
	struct stat raw, compressed, level10, level19;
	int fd, stronger, root;
	struct space_stats stats;

	check(expected != NULL, "online fixture allocation");
	memset(expected, 0xcd, size);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "recompress=2") < 0 &&
	      errno == EROFS, "read-only worker rejection");
	check(mount(LOOP, ROOT, "compressfs", 0, "recompress=86401") < 0 &&
	      errno == EINVAL, "worker interval range");
	check(mount(LOOP, ROOT, "compressfs", 0, "recompress=2") == 0, "online recompression mount");
	stronger = open_file(ROOT "/z-level");
	check(fstat(stronger, &level10) == 0 && level10.st_blocks > 8 &&
	      level10.st_blocks < CHUNK / 512, "initial level-10 allocation");
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0, "online fixture open");
	check(write(fd, expected, size) == (ssize_t)size, "write raw extent");
	check(fstat(fd, &raw) == 0 && raw.st_blocks == (off_t)size / 512, "raw allocation");
	stats = space_stats(fd);
	check(stats.logical == size && stats.stored == size && stats.raw == 8 &&
	      stats.zstd == 0, "account raw extent before recompression");
	for (int i = 0; i < 24; i++) {
		const volatile unsigned char *mapping;

		check(posix_fadvise(fd, 0, 4096, POSIX_FADV_DONTNEED) == 0,
		      "discard cached file page before mapped demand read");
		mapping = mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, fd, 0);
		check(mapping != MAP_FAILED && madvise((void *)mapping, 4096, MADV_RANDOM) == 0,
		      "disable speculative mapped readahead");
		check(mapping[i] == expected[i], "demand fault sees hot data");
		check(munmap((void *)mapping, 4096) == 0, "unmap hot data");
		check(fstat(fd, &compressed) == 0 && compressed.st_blocks == raw.st_blocks,
		      "hot data stays raw");
		usleep(100000);
	}

	for (int i = 0; i < 75; i++) {
		check(fstat(fd, &compressed) == 0, "poll compression stats");
		if (compressed.st_blocks == 8 * 8)
			break;
		usleep(100000);
	}
	check(compressed.st_blocks == 8 * 8 && compressed.st_size == raw.st_size &&
	      compressed.st_mtim.tv_sec == raw.st_mtim.tv_sec &&
	      compressed.st_mtim.tv_nsec == raw.st_mtim.tv_nsec, "cold compression and unchanged metadata");
	stats = space_stats(fd);
	check(stats.logical == size && stats.mapped == size && stats.stored == 8 * 13 &&
	      stats.allocated == 8 * 4096 && stats.raw == 0 && stats.zstd == 8,
	      "account recompressed extent");
	for (size_t offset = 0; offset < size; offset += 4093)
		check_window(fd, expected, size, offset, 4099);
	close(fd);
	for (int i = 0; i < 80; i++) {
		check(fstat(stronger, &level19) == 0, "poll level-19 allocation");
		if (level19.st_blocks < level10.st_blocks)
			break;
		usleep(100000);
	}
	check(level19.st_blocks < level10.st_blocks && level19.st_size == level10.st_size &&
	      level19.st_mtim.tv_sec == level10.st_mtim.tv_sec &&
	      level19.st_mtim.tv_nsec == level10.st_mtim.tv_nsec, "level-19 replacement");
	root = open_file(ROOT);
	check(io_metric(root, "encode_attempts") >= 2 &&
	      io_metric(root, "encode_input_bytes") >= 2 * CHUNK &&
	      io_metric(root, "encode_ns") > 0 &&
	      io_metric(root, "level10_commits") >= 8 &&
	      io_metric(root, "level19_commits") >= 1, "background compression counters");
	check(io_metric(root, "encode_simple_successes") >= 8 &&
	      io_metric(root, "encode_simple_ns") <= io_metric(root, "encode_ns"),
	      "account native frame encoding during cold recompression");
	check(io_metric(root, "encode_workspace_bytes") > 0 &&
	      io_metric(root, "encode_workspace_bytes") <= 32 * 1024 * 1024 &&
	      io_metric(root, "encode_workspace_allocs") > 0 &&
	      io_metric(root, "encode_workspace_allocs") <= 2 &&
	      io_metric(root, "encode_attempts") >= 9, "encoder workspace reused across cold chunks");
	close(root);
	close(stronger);
	check(umount(ROOT) == 0, "drain worker at unmount");
	detach(loop);

	loop = attach("v2-online", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0, "compressed remount");
	fd = open_file(ROOT "/sample");
	check(fstat(fd, &compressed) == 0 && compressed.st_blocks == 8 * 8, "durable compressed allocation");
	for (size_t offset = 0; offset < size; offset += 4093)
		check_window(fd, expected, size, offset, 4099);
	close(fd);
	int level_source = open_file("/fixtures/v2-level19");
	check(read(level_source, expected, CHUNK) == CHUNK, "level-19 fixture data");
	close(level_source);
	stronger = open_file(ROOT "/z-level");
	check(fstat(stronger, &compressed) == 0 && compressed.st_blocks == level19.st_blocks,
	      "durable level-19 allocation");
	for (size_t offset = 0; offset < CHUNK; offset += 4093)
		check_window(stronger, expected, CHUNK, offset, 4099);
	close(stronger);
	check(umount(ROOT) == 0, "compressed unmount");
	detach(loop);
	free(expected);
	puts("VM: mapped demand reads kept eight chunks raw, then cold level-10 and level-19 compression persisted");
}

static void verify_low_space_recompression(void)
{
	int loop = attach("v2-recompress-low-space", 1);
	struct statfs space;
	struct space_stats stats;
	unsigned char *data = malloc(2 * CHUNK);
	int fd, root;

	check(data != NULL, "allocate low-space compression data");
	memset(data, 'L', 2 * CHUNK);
	check(mount(LOOP, ROOT, "compressfs", 0, NULL) == 0,
	      "mount low-space compression fixture");
	root = open_file(ROOT);
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0 && write(fd, data, 2 * CHUNK) == 2 * CHUNK &&
	      fstatfs(fd, &space) == 0 && space.f_bavail == 3,
	      "leave less than one raw chunk free");
	check(mount(LOOP, ROOT, "compressfs", MS_REMOUNT, "recompress=60") == 0,
	      "enable recompression after writing to a mount without a worker");
	check(mount(LOOP, ROOT, "compressfs", MS_REMOUNT, "recompress=0") == 0,
	      "pause recompression with candidates pending");
	uint64_t paused_runs = io_metric(root, "recompress_runs");

	sleep(3);
	check(space_stats(fd).raw == 2 && io_metric(root, "encode_attempts") == 0 &&
	      io_metric(root, "recompress_runs") == paused_runs,
	      "paused worker leaves cold data raw and schedules no scans");
	check(mount(LOOP, ROOT, "compressfs", MS_REMOUNT, "recompress=1") == 0,
	      "resume recompression");

	for (int i = 0; i < 80; i++) {
		stats = space_stats(fd);
		if (stats.zstd == 2 && io_metric(root, "recompress_reclaims"))
			break;
		usleep(100000);
	}
	check(stats.zstd == 2 && stats.allocated == 2 * 4096 &&
	      fstatfs(fd, &space) == 0 && space.f_bavail == 2 * CHUNK / 4096 + 1,
	      "idle checkpoint rotation releases both replaced chunks");
	check(io_metric(root, "recompress_saved_bytes") == 2 * (CHUNK - 4096) &&
	      io_metric(root, "recompress_pick_ns") > 0 &&
	      io_metric(root, "recompress_publish_ns") > 0,
	      "recompression accounts for saved blocks and time by phase");
	close(root);
	check(fsync(fd) == 0, "sync low-space compression");
	close(fd);
	check(umount(ROOT) == 0, "unmount low-space compression fixture");
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0,
	      "remount low-space compression fixture");
	fd = open_file(ROOT "/sample");
	for (size_t offset = 0; offset < 2 * CHUNK; offset += 4096)
		check_window(fd, data, 2 * CHUNK, offset, 4096);
	close(fd);
	check(umount(ROOT) == 0, "unmount verified low-space compression fixture");
	detach(loop);
	free(data);
	puts("VM: cold recompression reclaimed space below the raw-chunk reserve");
}

static uint64_t checkpoint_sequence(int fd)
{
	unsigned char block[64];
	uint64_t highest = 0;

	for (unsigned int slot = 0; slot < 2; slot++) {
		uint64_t sequence;

		check(pread(fd, block, sizeof(block), slot * 4096) == sizeof(block),
		      "read checkpoint header");
		if (!memcmp(block, "CFS2COW", 8)) {
			memcpy(&sequence, block + 40, sizeof(sequence));
			sequence = le64toh(sequence);
			if (sequence > highest)
				highest = sequence;
		}
	}
	return highest;
}

static void verify_short_copy(const unsigned char *expected)
{
	void *unreadable = mmap(NULL, 4096, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	struct iovec vectors[2] = {
		{ .iov_base = (void *)expected, .iov_len = 61 },
		{ .iov_base = unreadable, .iov_len = 4096 },
	};
	int fd = open(ROOT "/second", O_RDWR);

	check(fd >= 0 && unreadable != MAP_FAILED, "faulting userspace buffer setup");
	check(writev(fd, vectors, 2) == 61, "short write on userspace copy fault");
	check(lseek(fd, 0, SEEK_CUR) == 61, "short copy advances file position");
	check_window(fd, expected, 61, 0, 80);
	check(fsync(fd) == 0, "persist accepted copy prefix");
	check(munmap(unreadable, 4096) == 0, "unmap faulting userspace buffer");
	close(fd);
}

static void verify_batch(void)
{
	const size_t limit = 8 * CHUNK;
	const size_t size = 9 * CHUNK + 17;
	unsigned char *expected = malloc(size);
	int loop, fd;
	uint64_t start;
	struct stat st;

	check(expected != NULL, "batch test allocation");
	for (size_t i = 0; i < size; i++)
		expected[i] = (i / CHUNK) * 13 + i % 251;

	loop = attach("v2-batch", 1);
	start = checkpoint_sequence(loop);
	check(mount(LOOP, ROOT, "compressfs", 0, "writeback") == 0, "batch mount");
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0, "batch open");
	check(write(fd, expected, size) == (ssize_t)limit, "eight-chunk write limit");
	check(lseek(fd, CHUNK - 1, SEEK_DATA) == CHUNK - 1 &&
	      lseek(fd, 0, SEEK_HOLE) == (off_t)limit, "seek crosses contiguous staged extents");
	check_window(fd, expected, limit, 5 * CHUNK - 3, 29);
	check_window(fd, expected, limit, 7 * CHUNK - 3, 29);
	check(fsync(fd) == 0 && checkpoint_sequence(loop) == start + 1,
	      "eight chunks share a checkpoint");
	check(write(fd, expected + limit, size - limit) == (ssize_t)(size - limit),
	      "batch tail position");
	check(fdatasync(fd) == 0 && checkpoint_sequence(loop) == start + 2,
	      "tail shares a second checkpoint");
	close(fd);
	verify_short_copy(expected);
	check(umount(ROOT) == 0, "batch unmount");
	detach(loop);

	loop = attach("v2-batch", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0, "batch remount");
	fd = open_file(ROOT "/sample");
	check(fstat(fd, &st) == 0 && st.st_size == (off_t)size, "batch durable size");
	for (size_t offset = 0; offset < size; offset += 4093)
		check_window(fd, expected, size, offset, 4099);
	close(fd);
	check(umount(ROOT) == 0, "batch remount unmount");
	detach(loop);

	loop = attach("v2-batch-full", 1);
	check(mount(LOOP, ROOT, "compressfs", 0, "writeback") == 0, "short batch mount");
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0, "short batch open");
	check(write(fd, expected, 2 * CHUNK) == CHUNK, "batch prefix fits before ENOSPC");
	check(lseek(fd, 0, SEEK_CUR) == CHUNK && fstat(fd, &st) == 0 &&
	      st.st_size == CHUNK, "prefix position and size");
	check(write(fd, expected + CHUNK, 1) < 0 && errno == ENOSPC, "batch tail ENOSPC");
	check(fsync(fd) == 0, "prefix recovery checkpoint");
	check_window(fd, expected, CHUNK, CHUNK - 31, 61);
	close(fd);
	check(umount(ROOT) == 0, "short batch unmount");
	detach(loop);
	free(expected);
	puts("VM: multi-chunk checkpoint batching, deferred reads and partial ENOSPC verified");
}

static void verify_codec(void)
{
	const char *const rejected[] = {
		"codec-window", "codec-dict", "codec-unknown", "codec-reserved",
		"codec-block-type", "codec-concatenated", "codec-skippable", "codec-checksum",
		"codec-length-mismatch",
	};
	const unsigned char expected[] = "xxxxxxxxxxxxx";
	const char *const accepted[] = {
		"codec-rle", "codec-checked-rle", "codec-mixed", "codec-empty-blocks",
	};
	int loop, fd;

	for (size_t i = 0; i < sizeof(accepted) / sizeof(accepted[0]); i++) {
		loop = attach(accepted[i], 0);
		check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0, accepted[i]);
		fd = open_file(ROOT "/sample");
		check_window(fd, expected, sizeof(expected) - 1, 0, sizeof(expected));
		int root = open_file(ROOT);

		check(io_metric(root, "decode_workspace_inits") == 0,
		      "simple frames decode without a kernel Zstd workspace");
		check(io_metric(root, "decode_simple_successes") == 1 &&
		      io_metric(root, "decode_simple_ns") == io_metric(root, "decode_ns"),
		      "account successful Rust decoding separately");
		close(root);
		close(fd);
		check(umount(ROOT) == 0, accepted[i]);
		detach(loop);
	}

	for (size_t i = 0; i < sizeof(rejected) / sizeof(rejected[0]); i++) {
		char byte;

		loop = attach(rejected[i], 0);
		check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0, rejected[i]);
		fd = open_file(ROOT "/sample");
		check(read(fd, &byte, 1) == -1 && errno == EIO, rejected[i]);
		close(fd);
		check(umount(ROOT) == 0, rejected[i]);
		detach(loop);
	}
	puts("VM: Zstd frame conformance and checksum failures verified");
}

static void expect_fsck_status(const char *option, int expected)
{
	int status;
	pid_t child = fork();

	check(child >= 0, "fork block-device checker");
	if (!child) {
		execl("/fsck.compressfs", "fsck.compressfs", option, LOOP, NULL);
		perror("exec guest fsck");
		_exit(127);
	}
	check(waitpid(child, &status, 0) == child, "wait for block-device checker");
	if (WIFSIGNALED(status))
		fprintf(stderr, "Guest fsck received signal %d\n", WTERMSIG(status));
	check(WIFEXITED(status) && WEXITSTATUS(status) == expected,
	      "block-device checker exit status");
}

enum { HISTORY_HITS, HISTORY_MISSES, HISTORY_PREFLUSH, HISTORY_FINAL_FLUSH, HISTORY_METRICS };
static const char *const history_metrics[HISTORY_METRICS] = {
	[HISTORY_HITS] = "read_buffer_hits",
	[HISTORY_MISSES] = "read_buffer_misses",
	[HISTORY_PREFLUSH] = "preflush_ns",
	[HISTORY_FINAL_FLUSH] = "final_flush_ns",
};

static void verify_stats_recorder(uint64_t counters[2][HISTORY_METRICS])
{
	static const char magic[] = "SQLite format 3";
	char header[sizeof(magic)];
	int status, fd;
	pid_t child;
	int root = open_file(ROOT);

	fd = open_file(ROOT "/sample");
	const char *const mount_ids[] = { "mount_id_hi", "mount_id_lo" };
	for (size_t i = 0; i < sizeof(mount_ids) / sizeof(mount_ids[0]); i++) {
		uint64_t expected = io_metric(root, mount_ids[i]);

		check(report_metric(root, STATS_XATTR, mount_ids[i]) == expected &&
		      report_metric(fd, STATS_XATTR, mount_ids[i]) == expected,
		      "volume space, file space, and I/O reports share a mount identity");
	}
	close(fd);
	for (int sample = 0; sample < 3; sample++) {
		if (sample == 1) {
			unsigned char byte;

			fd = open_file(ROOT "/sample");
			check(pread(fd, &byte, 1, 0) == 1, "exercise backing read between history samples");
			close(fd);
			fd = open(ROOT "/empty", O_WRONLY | O_CLOEXEC);
			check(fd >= 0 && write(fd, "S", 1) == 1 && fsync(fd) == 0,
			      "exercise both checkpoint flushes between history samples");
			close(fd);
		}
		if (sample < 2)
			for (int metric = 0; metric < HISTORY_METRICS; metric++)
				counters[sample][metric] = io_metric(root, history_metrics[metric]);
		child = fork();
		check(child >= 0, "fork accounting recorder");
		if (!child) {
			execl("/cfsstat", "cfsstat", sample == 2 ? "--record-file" : "--record",
			      "/samples.sqlite", sample == 2 ? ROOT "/sample" : ROOT, NULL);
			perror("exec cfsstat");
			_exit(127);
		}
		check(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
		      WEXITSTATUS(status) == 0, "record accounting sample from mounted volume");
	}
	close(root);
	check(counters[1][HISTORY_HITS] >= counters[0][HISTORY_HITS] &&
	      counters[1][HISTORY_MISSES] >= counters[0][HISTORY_MISSES] &&
	      (counters[1][HISTORY_HITS] > counters[0][HISTORY_HITS] ||
	       counters[1][HISTORY_MISSES] > counters[0][HISTORY_MISSES]),
	      "backing reads changed live counters between history samples");
	check(!counters[0][HISTORY_PREFLUSH] && !counters[0][HISTORY_FINAL_FLUSH] &&
	      counters[1][HISTORY_PREFLUSH] && counters[1][HISTORY_FINAL_FLUSH],
	      "both flush timers changed between history samples");
	fd = open_file("/samples.sqlite");
	check(read(fd, header, sizeof(header)) == sizeof(header) &&
	      !memcmp(header, magic, sizeof(magic)), "accounting database is SQLite");
	close(fd);
	puts("VM: cfsstat records mounted filesystem samples in SQLite");
}

static void record_volume_sample(const char *database)
{
	int status;
	pid_t child = fork();

	check(child >= 0, "fork volume accounting recorder");
	if (!child) {
		execl("/cfsstat", "cfsstat", "--record", database, ROOT, NULL);
		perror("exec cfsstat");
		_exit(127);
	}
	check(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
	      WEXITSTATUS(status) == 0, "record volume accounting sample");
}

static void export_stats_range(const char *database, const char *path,
			       const char *from, const char *to)
{
	int status;
	pid_t child = fork();

	check(child >= 0, "fork accounting history export");
	if (!child) {
		int fd = open(path, O_WRONLY | O_CREAT | O_EXCL, 0600);

		check(fd >= 0 && dup2(fd, STDOUT_FILENO) == STDOUT_FILENO,
		      "capture accounting history");
		close(fd);
		if (from)
			execl("/cfsstat", "cfsstat", "--delta", database, from, to, NULL);
		else
			execl("/cfsstat", "cfsstat", "--history", database, NULL);
		perror("exec cfsstat history");
		_exit(127);
	}
	check(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
	      WEXITSTATUS(status) == 0, "export accounting history after unmount");
}

static void export_stats(const char *database, const char *path, bool delta)
{
	export_stats_range(database, path, delta ? "1" : NULL, delta ? "2" : NULL);
}

static void verify_stats_history(const uint64_t counters[2][HISTORY_METRICS])
{
	FILE *output;
	char *line = NULL;
	size_t size = 0;
	export_stats("/samples.sqlite", "/samples.jsonl", false);
	output = fopen("/samples.jsonl", "r");
	check(output != NULL, "open exported accounting history");
	for (int sample = 0; sample < 2; sample++) {
		check(getline(&line, &size, output) > 0 &&
		      strstr(line, "\"mount_path_hex\":\"2f6d6e74\"") &&
		      strstr(line, "\"volume_uuid_hi\"") && strstr(line, "\"mount_id_hi\""),
		      "exported sample includes mounted volume identity");
		for (int metric = 0; metric < HISTORY_METRICS; metric++) {
			char wanted[64];

			snprintf(wanted, sizeof(wanted), "\"%s\":\"%llu\"", history_metrics[metric],
				 (unsigned long long)counters[sample][metric]);
			check(strstr(line, wanted) != NULL, "exported counter matches live sample");
		}
	}
	check(getline(&line, &size, output) > 0 &&
	      strstr(line, "\"file_path_hex\":\"2f6d6e742f73616d706c65\"") &&
	      strstr(line, "\"inode_number\"") && strstr(line, "\"mount_id_hi\"") &&
	      strstr(line, "\"volume_uuid_hi\"") && strstr(line, "\"io\":{}"),
	      "exported regular file has its own accounting and volume identity");
	check(getline(&line, &size, output) < 0 && feof(output), "exactly three history samples");
	free(line);
	fclose(output);
	puts("VM: SQLite history preserves backing-buffer and flush counters after unmount");
}

static void expect_device_maintenance_format(const char *device, const char *operation,
					     const char *format, const char *argument, int expected)
{
	int status;
	pid_t child = fork();

	check(child >= 0, "fork device maintenance tool");
	if (!child) {
		execl("/mkcompressfs", "mkcompressfs", format, operation, device,
		      argument, NULL);
		perror("exec guest device maintenance tool");
		_exit(127);
	}
	check(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
	      WEXITSTATUS(status) == expected, "device maintenance exit status");
}

static void expect_device_maintenance(const char *device, const char *operation, int expected)
{
	expect_device_maintenance_format(device, operation, "--v3",
					 !strcmp(operation, "trim-device") ? "--force" : NULL, expected);
}

static void expect_format_device_at(const char *device, const char *format,
				    const char *source, const char *option, const char *second_option,
				    int expected)
{
	int status;
	pid_t child = fork();

	check(child >= 0, "fork device formatter");
	if (!child) {
		execl("/mkcompressfs", "mkcompressfs", format, "format-device", device,
		      "--force", "82a67fe781144c36aa19f4817be3dd3b", source, option, second_option, NULL);
		perror("exec guest device formatter");
		_exit(127);
	}
	check(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
	      WEXITSTATUS(status) == expected, "device formatter exit status");
}

static void verify_undersized_format_device(void)
{
	int output[2], status;
	char error[256];
	const char *image = "/fixtures/format-device";

	check(truncate(image, 4096) == 0, "shrink the blank loop fixture to one checkpoint");
	int loop = attach("format-device", 1);

	check(pipe(output) == 0, "capture undersized formatter diagnostic");
	pid_t child = fork();

	check(child >= 0, "fork undersized device preflight");
	if (!child) {
		close(output[0]);
		if (dup2(output[1], STDERR_FILENO) < 0)
			_exit(127);
		close(output[1]);
		execl("/mkfs.compressfs", "mkfs.compressfs", "--check", LOOP, NULL);
		_exit(127);
	}
	close(output[1]);
	FILE *stream = fdopen(output[0], "r");

	check(stream && fgets(error, sizeof(error), stream) &&
	      strstr(error, "no storage space"), "preflight reports insufficient checkpoint capacity");
	check(fclose(stream) == 0 && waitpid(child, &status, 0) == child &&
	      WIFEXITED(status) && WEXITSTATUS(status) == 1, "undersized device preflight fails");
	detach(loop);
	check(truncate(image, 2 * 1024 * 1024) == 0, "restore the blank loop fixture capacity");
}

static void expect_format_device(int expected)
{
	expect_format_device_at(LOOP, "--v3", "sample", NULL, NULL, expected);
}

static void inspect_device(const char *format, const char *device, const char *inode,
			   char *report, size_t capacity)
{
	int output[2], status;
	size_t bytes;
	FILE *stream;
	pid_t child;

	check(pipe(output) == 0, "capture offline volume inspection");
	child = fork();
	check(child >= 0, "fork offline volume inspection");
	if (!child) {
		close(output[0]);
		check(dup2(output[1], STDOUT_FILENO) == STDOUT_FILENO, "redirect inspect output");
		close(output[1]);
		execl("/mkcompressfs", "mkcompressfs", format, inode ? "inspect-file" : "inspect",
		      device, inode, NULL);
		_exit(127);
	}
	close(output[1]);
	stream = fdopen(output[0], "r");
	check(stream != NULL, "open inspect output");
	bytes = fread(report, 1, capacity - 1, stream);
	check(bytes > 0 && feof(stream) && fclose(stream) == 0, "read complete inspect output");
	report[bytes] = 0;
	check(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
	      WEXITSTATUS(status) == 0, "inspect unmounted volume");
}

static void verify_block_format(void)
{
	static const char * const fields[] = {
		"sequence", "checkpoint_roots", "checkpoint_degraded", "filesystem_bytes", "backing_device_bytes",
		"growable_bytes",
		"logical_bytes", "mapped_bytes", "stored_bytes", "allocated_bytes",
		"raw_extents", "zstd_extents", "retained_only_bytes", "free_data_bytes",
		"free_data_ranges", "largest_free_data_range_bytes",
		"extent_limit", "free_extent_slots",
	};
	unsigned long long mounted[sizeof(fields) / sizeof(fields[0])];
	char offline[1024];
	char live_report[1024];
	verify_undersized_format_device();
	int loop = attach("format-device", 1);
	struct statfs space;
	int fd;
	char byte;

	expect_format_device(0);
	expect_fsck_status("-n", 0);
	check(mount(LOOP, ROOT, "compressfs", 0, NULL) == 0, "mount newly formatted device");
	verify_accounting_xattr_names();
	expect_format_device(1);
	expect_device_maintenance(LOOP, "grow", 1);
	expect_device_maintenance(LOOP, "reclaim", 1);
	expect_device_maintenance(LOOP, "trim-device", 1);
	expect_device_maintenance(LOOP, "inspect", 1);
	int root = open_file(ROOT);
	ssize_t report_size = fgetxattr(root, STATS_XATTR, NULL, 0);

	check(report_size > 1 && (size_t)report_size <= sizeof(live_report), "query exact stats report size");
	check(fgetxattr(root, STATS_XATTR, live_report, report_size - 1) < 0 && errno == ERANGE,
	      "short stats buffer is rejected");
	check(fgetxattr(root, STATS_XATTR, live_report, report_size) == report_size &&
	      live_report[report_size - 1] == '\n', "exact stats buffer receives whole report");

	check(report_metric(root, STATS_XATTR, "checkpoint_roots") == 1 &&
	      !report_metric(root, STATS_XATTR, "checkpoint_degraded"),
	      "fresh device has an unused checkpoint slot");
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0 && write(fd, "A", 1) == 1 && fsync(fd) == 0 &&
	      pwrite(fd, "B", 1, 0) == 1 && fsync(fd) == 0 &&
	      pwrite(fd, "F", 1, 0) == 1 && fsync(fd) == 0, "write newly formatted device");
	check(report_metric(root, STATS_XATTR, "checkpoint_roots") == 2 &&
	      !report_metric(root, STATS_XATTR, "checkpoint_degraded"),
	      "commits establish checkpoint redundancy");
	check(report_metric(root, STATS_XATTR, "retained_only_bytes") == 4096,
	      "old checkpoint pins overwritten block");
	check(report_metric(root, STATS_XATTR, "free_data_ranges") == 2,
	      "rotated checkpoint leaves a free gap before the retained blocks");
	for (size_t i = 0; i < sizeof(fields) / sizeof(fields[0]); i++)
		mounted[i] = report_metric(root, STATS_XATTR, fields[i]);
	close(root);
	close(fd);
	check(umount(ROOT) == 0, "unmount newly formatted device");
	unsigned char slots_before[8192], slots_after[8192];

	check(pread(loop, slots_before, sizeof(slots_before), 0) == sizeof(slots_before),
	      "capture fixed-table checkpoint slots before formatting refusal");
	expect_format_device(1);
	check(pread(loop, slots_after, sizeof(slots_after), 0) == sizeof(slots_after) &&
	      !memcmp(slots_before, slots_after, sizeof(slots_before)),
	      "formatter leaves both unmounted checkpoint slots unchanged");
	inspect_device("--v3", LOOP, NULL, offline, sizeof(offline));
	for (size_t i = 0; i < sizeof(fields) / sizeof(fields[0]); i++)
		check(metric_value(offline, fields[i]) == mounted[i], fields[i]);
	check(strstr(offline, "\nvolume_uuid=82a67fe781144c36aa19f4817be3dd3b\n") != NULL,
	      "offline inspection reports the formatted volume UUID");
	puts("VM: mounted and offline accounting agree for the same retained checkpoints");
	expect_device_maintenance(LOOP, "trim-device", 0);
	expect_fsck_status("-n", 0);
	expect_device_maintenance(LOOP, "reclaim", 0);
	expect_device_maintenance(LOOP, "trim-device", 0);
	expect_fsck_status("-n", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0, "remount formatted device");
	root = open_file(ROOT);
	check(!report_metric(root, STATS_XATTR, "retained_only_bytes"),
	      "offline reclaim releases overwritten block");
	close(root);
	fd = open_file(ROOT "/sample");
	check(read(fd, &byte, 1) == 1 && byte == 'F', "read durable data after device format");
	close(fd);
	check(umount(ROOT) == 0, "unmount formatted device");
	detach(loop);

	check(truncate("/fixtures/format-device", 3 * 1024 * 1024) == 0,
	      "extend detached device backing file");
	loop = attach("format-device", 1);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0,
	      "mount old checkpoint on enlarged device");
	check(statfs(ROOT, &space) == 0 && space.f_blocks == 512, "old geometry remains active");
	verify_capacity_report(2 * 1024 * 1024, 3 * 1024 * 1024);
	check(umount(ROOT) == 0, "unmount before offline growth");
	inspect_device("--v3", LOOP, NULL, offline, sizeof(offline));
	check(metric_value(offline, "growable_bytes") == 1024 * 1024,
	      "offline inspection reports the same growable capacity as the mount");
	expect_device_maintenance(LOOP, "inspect", 0);
	expect_device_maintenance(LOOP, "grow", 0);
	expect_fsck_status("-n", 0);
	detach(loop);
	check(truncate("/fixtures/format-device", 2 * 1024 * 1024) == 0,
	      "temporarily shorten the grown fixed-layout device");
	loop = attach("format-device", 1);
	check(mount(LOOP, ROOT, "compressfs", 0, NULL) < 0 && errno == EUCLEAN,
	      "refuse a writable mount that would overwrite the larger checkpoint");
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0,
	      "read the older fixed-layout checkpoint on the short device");
	root = open_file(ROOT);
	check(report_metric(root, STATS_XATTR, "checkpoint_degraded") == 1 &&
	      close(root) == 0 && umount(ROOT) == 0,
	      "identify the old fixed-layout checkpoint as degraded");
	expect_fsck_status("--repair-in-place", 4);
	detach(loop);
	check(truncate("/fixtures/format-device", 3 * 1024 * 1024) == 0,
	      "restore the fixed-layout device size");
	loop = attach("format-device", 1);
	expect_fsck_status("-n", 0);
	check(mount(LOOP, ROOT, "compressfs", 0, NULL) == 0, "mount grown device");
	check(statfs(ROOT, &space) == 0 && space.f_blocks == 768, "publish grown geometry");
	verify_capacity_report(3 * 1024 * 1024, 3 * 1024 * 1024);
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0 && read(fd, &byte, 1) == 1 && byte == 'F', "preserve data on grown device");
	for (int chunk = 0; chunk < 11; chunk++) {
		unsigned char *payload = calloc(CHUNK, 1);

		check(payload && pwrite(fd, payload, CHUNK, (off_t)(chunk + 1) * CHUNK) == CHUNK,
		      "allocate data beyond the old device capacity");
		free(payload);
	}
	check(fsync(fd) == 0, "sync grown device");
	close(fd);
	check(umount(ROOT) == 0, "unmount grown device");
	expect_fsck_status("-n", 0);
	detach(loop);
	puts("VM: format, mount, write, fsck, remount and grow on a disposable block device");
}

static void verify_block_fsck(void)
{
	uint64_t counters[2][HISTORY_METRICS];
	int loop = attach("v2-accounting", 1);

	expect_fsck_status("-n", 0);
	check(mount(LOOP, ROOT, "compressfs", 0, "writeback") == 0,
	      "mount device for checker exclusion");
	expect_fsck_status("-n", 8);
	expect_fsck_status("--repair-in-place", 8);
	verify_stats_recorder(counters);
	check(umount(ROOT) == 0, "unmount device for checker");
	verify_stats_history(counters);
	expect_fsck_status("-n", 0);
	detach(loop);
	loop = attach("v2-bad-latest-snapshot", 1);
	expect_fsck_status("-n", 4);
	expect_fsck_status("--repair-in-place", 1);
	expect_fsck_status("-n", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0,
	      "mount repaired block device");
	close(open_file(ROOT "/sample"));
	check(umount(ROOT) == 0, "unmount repaired block device");
	detach(loop);
	puts("VM: fsck repairs unmounted block devices and refuses mounted devices");
}

static void verify_readonly_remount(void)
{
	int loop = attach("v2-remount", 1);
	unsigned char *payload = malloc(CHUNK);
	char *line = NULL;
	size_t capacity = 0;
	struct space_stats stats;
	FILE *mountinfo;
	int fd, root;
	int found = 0;

	check(payload != NULL, "allocate remount payload");
	memset(payload, 'R', CHUNK);
	check(mount(LOOP, ROOT, "compressfs", 0, "writeback,recompress=1") == 0,
	      "mount for read-only transition");
	check(mkdir("/proc", 0700) == 0 && mount("proc", "/proc", "proc", 0, NULL) == 0,
	      "mount proc for mount options");
	check(mount(LOOP, ROOT, "compressfs", MS_REMOUNT, "recompress=2") == 0,
	      "retune an enabled recompression policy");
	mountinfo = fopen("/proc/self/mountinfo", "r");
	check(mountinfo != NULL, "open mountinfo");
	while (getline(&line, &capacity, mountinfo) >= 0)
		if (strstr(line, " /mnt ") && strstr(line, ",writeback,recompress=2") &&
		    strstr(line, ",no_pair_readahead"))
			found = 1;
	check(!ferror(mountinfo) && found, "mountinfo lists CompressFS options");
	free(line);
	fclose(mountinfo);
	check(umount("/proc") == 0, "unmount proc");
	check(mount(LOOP, ROOT, "compressfs", MS_REMOUNT, "writeback,recompress=2") == 0,
	      "idempotent remount options");

	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0, "open writable file before remount");
	check(mount(LOOP, ROOT, "compressfs", MS_REMOUNT | MS_RDONLY, NULL) < 0 &&
	      errno == EBUSY, "read-only remount rejects an open writer");
	check(write(fd, payload, CHUNK) == CHUNK && close(fd) == 0,
	      "stage data without an explicit fsync");
	check(mount(LOOP, ROOT, "compressfs", MS_REMOUNT | MS_RDONLY,
		    "writeback,recompress=2") == 0, "read-only remount drains writes");
	check(open(ROOT "/sample", O_WRONLY) < 0 && errno == EROFS, "write open after remount");
	root = open_file(ROOT);
	check(report_metric(root, STATS_XATTR, "free_data_bytes") > 0 &&
	      !report_metric(root, STATS_XATTR, "allocatable_data_bytes"),
	      "read-only mount exposes capacity without advertising write space");
	sleep(3);
	fd = open_file(ROOT "/sample");
	stats = space_stats(fd);
	check(stats.sequence == 1 && stats.logical == CHUNK && stats.raw == 1 &&
	      !stats.pending && !stats.frozen, "remount drains writes and stops recompression");
	check_window(fd, payload, CHUNK, CHUNK - 512, 512);
	close(fd);
	check(mount(LOOP, ROOT, "compressfs", MS_REMOUNT, NULL) == 0,
	      "resume writes on an originally writable mount");
	check(report_metric(root, STATS_XATTR, "allocatable_data_bytes") ==
	      report_metric(root, STATS_XATTR, "free_data_bytes") &&
	      report_metric(root, STATS_XATTR, "allocatable_data_bytes") > 0,
	      "writable remount advertises allocatable data again");
	close(root);
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0 && pwrite(fd, "W", 1, 0) == 1 && fsync(fd) == 0,
	      "publish another checkpoint after resuming");
	for (int i = 0; i < 80; i++) {
		stats = space_stats(fd);
		if (stats.zstd == 1)
			break;
		usleep(100000);
	}
	check(stats.zstd == 1 && !stats.frozen, "recompression restarts after resuming writes");
	payload[0] = 'W';
	payload[CHUNK - 1] = 'U';
	check(pwrite(fd, payload + CHUNK - 1, 1, CHUNK - 1) == 1 &&
	      close(fd) == 0, "accept final write without an explicit fsync");
	check(umount(ROOT) == 0, "unmount after resuming writes");
	detach(loop);

	check(syscall(SYS_delete_module, "compressfs", O_NONBLOCK) == 0,
	      "unload after writable mount and background maintenance");
	load("/compressfs.ko", "");
	loop = attach("v2-remount", 1);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0,
	      "reopen image after read-only transition");
	check(mount(LOOP, ROOT, "compressfs", MS_REMOUNT, NULL) < 0 &&
	      (errno == EROFS || errno == EACCES), "initially read-only mount cannot acquire writable state by remount");
	fd = open_file(ROOT "/sample");
	check_window(fd, payload, CHUNK, 0, 4096);
	check_window(fd, payload, CHUNK, CHUNK - 512, 512);
	close(fd);
	check(umount(ROOT) == 0, "reopened image unmount");
	detach(loop);
	free(payload);
	puts("VM: read-only remount, module reload and durable unmount writeback verified");
}

static void verify_v3(void)
{
	int loop = attach("v3-appended", 1);
	struct stat original, appended, attributes;
	struct timespec times[2] = {
		{ .tv_sec = 1000000000, .tv_nsec = 123456789 },
		{ .tv_sec = 1000000001, .tv_nsec = 987654321 },
	};
	struct space_stats stats;
	int fd, old, dir, renamed, status;
	pid_t writer;
	struct statfs capacity;

	check(mount(LOOP, ROOT, "compressfs", 0, "writeback,recompress=60") == 0,
	      "mount v3 appended namespace");
	old = open_file(ROOT "/z");
	check(fstat(old, &original) == 0 && original.st_ino == 2, "first inode keeps its key");
	check_window(old, (const unsigned char *)"original inode", 14, 0, 14);
	fd = open(ROOT "/a", O_RDWR);
	check(fd >= 0 && fstat(fd, &appended) == 0 && appended.st_ino == 3,
	      "appended file gets a new inode key");
	check(write(fd, "new payload", 11) == 11 && fsync(fd) == 0, "commit appended file data");
	stats = space_stats(fd);
	check(stats.format == 3 && stats.sequence == 3 && stats.logical == 11,
	      "v3 version survives kernel commit");
	close(fd);
	check(statfs(ROOT, &capacity) == 0 && capacity.f_ffree == 254, "initial v3 inode count");
	mode_t mask = umask(0027);
	gid_t gid = getegid();

	check(setegid(1234) == 0, "choose create group");
	fd = open(ROOT "/first", O_CREAT | O_EXCL | O_RDWR, 0666);
	check(setegid(gid) == 0, "restore create group");
	umask(mask);
	check(fd >= 0 && fstat(fd, &appended) == 0 && appended.st_ino == 4 &&
	      (appended.st_mode & 0777) == 0640 && appended.st_size == 0 &&
	      appended.st_uid == 0 && appended.st_gid == 1234,
	      "live create persists requested mode and stable inode");
	check(open(ROOT "/first", O_CREAT | O_EXCL | O_RDWR, 0600) < 0 && errno == EEXIST,
	      "exclusive duplicate create");
	check(write(fd, "created", 7) == 7, "write newly created file");
	close(fd);
	dir = open_file(ROOT);
	check(fsync(dir) == 0, "root directory fsync drains staged data");
	close(dir);
	check(statfs(ROOT, &capacity) == 0 && capacity.f_ffree == 253, "updated v3 inode count");
	check(syscall(SYS_renameat2, AT_FDCWD, ROOT "/z", AT_FDCWD, ROOT "/first",
		      RENAME_NOREPLACE) < 0 && errno == EEXIST, "no-replace collision");
	check(rename(ROOT "/z", ROOT "/renamed") == 0, "rename to unused name");
	check(open(ROOT "/z", O_RDONLY) < 0 && errno == ENOENT, "old name is absent");
	renamed = open_file(ROOT "/renamed");
	check(fstat(renamed, &original) == 0 && original.st_ino == 2, "rename keeps inode key");
	close(renamed);
	check_window(old, (const unsigned char *)"original inode", 14, 0, 14);
	fd = open_file(ROOT "/first");
	check(syscall(SYS_renameat2, AT_FDCWD, ROOT "/renamed", AT_FDCWD, ROOT "/first",
		      RENAME_EXCHANGE) == 0, "exchange existing v3 names");
	check_window(old, (const unsigned char *)"original inode", 14, 0, 14);
	check_window(fd, (const unsigned char *)"created", 7, 0, 7);
	close(fd);
	close(old);
	fd = open_file(ROOT "/first");
	check(fstat(fd, &original) == 0 && original.st_ino == 2, "exchange first inode");
	check_window(fd, (const unsigned char *)"original inode", 14, 0, 14);
	close(fd);
	fd = open(ROOT "/renamed", O_RDWR);
	check(fd >= 0, "open file for metadata changes");
	check(fchown(fd, 1000, 1235) == 0 && fchmod(fd, 04777) == 0,
	      "commit owner and setuid permissions");
	check(fstat(fd, &attributes) == 0 && attributes.st_uid == 1000 &&
	      attributes.st_gid == 1235 && (attributes.st_mode & 07777) == 04777,
	      "check committed attributes");
	writer = fork();
	check(writer >= 0, "fork unprivileged writer");
	if (!writer) {
		if (setgid(1001) || setuid(1001) || pwrite(fd, "c", 1, 0) != 1 || fsync(fd))
			_exit(1);
		_exit(0);
	}
	check(waitpid(writer, &status, 0) == writer && WIFEXITED(status) &&
	      WEXITSTATUS(status) == 0, "unprivileged write succeeds");
	check(fstat(fd, &attributes) == 0 && (attributes.st_mode & 07777) == 0777,
	      "unprivileged write clears setuid");
	check(fchmod(fd, 0600) == 0 && fstat(fd, &attributes) == 0,
	      "persist chmod ctime without changing mtime");
	check(futimens(fd, times) == 0, "set explicit regular file times");
	check(fstat(fd, &attributes) == 0 &&
	      attributes.st_atim.tv_sec == times[0].tv_sec &&
	      attributes.st_atim.tv_nsec == times[0].tv_nsec &&
	      attributes.st_mtim.tv_sec == times[1].tv_sec &&
	      attributes.st_mtim.tv_nsec == times[1].tv_nsec, "check explicit times");
	times[0].tv_nsec = UTIME_OMIT;
	times[1].tv_nsec = UTIME_NOW;
	check(futimens(fd, times) == 0 && fstat(fd, &attributes) == 0 &&
	      attributes.st_atim.tv_nsec == 123456789 &&
	      attributes.st_mtim.tv_sec > times[1].tv_sec, "update mtime and omit atime");
	check_window(fd, (const unsigned char *)"created", 7, 0, 7);
	check(fstat(fd, &attributes) == 0 && attributes.st_atim.tv_nsec == 123456789,
	      "read preserves explicit atime");
	close(fd);
	check(umount(ROOT) == 0, "unmount v3");
	detach(loop);

	loop = attach("v3-appended", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0, "remount v3");
	fd = open_file(ROOT "/a");
	check_window(fd, (const unsigned char *)"new payload", 11, 0, 11);
	close(fd);
	fd = open_file(ROOT "/first");
	check_window(fd, (const unsigned char *)"original inode", 14, 0, 14);
	close(fd);
	check(open(ROOT "/z", O_RDONLY) < 0 && errno == ENOENT, "rename persists on disk");
	renamed = open_file(ROOT "/renamed");
	check(fstat(renamed, &appended) == 0 && appended.st_ino == 4 &&
	      (appended.st_mode & 07777) == 0600 && appended.st_uid == 1000 &&
	      appended.st_gid == 1235 &&
	      appended.st_atim.tv_sec == attributes.st_atim.tv_sec &&
	      appended.st_atim.tv_nsec == attributes.st_atim.tv_nsec &&
	      appended.st_ctim.tv_sec == attributes.st_ctim.tv_sec &&
	      appended.st_ctim.tv_nsec == attributes.st_ctim.tv_nsec &&
	      appended.st_mtim.tv_sec == attributes.st_mtim.tv_sec &&
	      appended.st_mtim.tv_nsec == attributes.st_mtim.tv_nsec,
	      "recovered exchanged inode mode, owner, atime, ctime, mtime and key");
	check_window(renamed, (const unsigned char *)"created", 7, 0, 7);
	close(renamed);
	check(umount(ROOT) == 0, "unmount reopened v3");
	detach(loop);
	loop = attach("v3-full", 1);
	check(mount(LOOP, ROOT, "compressfs", 0, NULL) == 0, "mount full v3 namespace");
	check(open(ROOT "/overflow", O_CREAT | O_EXCL | O_RDWR, 0600) < 0 && errno == ENOSPC,
	      "full v3 namespace reports ENOSPC");
	old = open_file(ROOT "/file-0");
	check(fstat(old, &original) == 0 && unlink(ROOT "/file-0") == 0,
	      "unlink a slot in the full namespace");
	check(open(ROOT "/overflow", O_CREAT | O_EXCL | O_RDWR, 0600) < 0 && errno == ENOSPC,
	      "open orphan slot cannot be reused");
	close(old);
	for (unsigned int i = 0; i < 100; i++) {
		check(statfs(ROOT, &capacity) == 0, "poll retired inode slots");
		if (capacity.f_ffree)
			break;
		usleep(20000);
	}
	check(capacity.f_ffree == 1, "retired slot is visible to statfs");
	fd = open(ROOT "/overflow", O_CREAT | O_EXCL | O_RDWR, 0600);
	check(fd >= 0 && fstat(fd, &appended) == 0 &&
	      appended.st_ino == original.st_ino && appended.st_size == 0 &&
	      (appended.st_mode & 0777) == 0600, "reused slot has fresh metadata");
	close(fd);
	check(umount(ROOT) == 0, "unmount full v3 namespace");
	detach(loop);
	loop = attach("v3-full", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0,
	      "mount roots straddling an inode reuse");
	fd = open_file(ROOT "/overflow");
	check(fstat(fd, &appended) == 0 && appended.st_ino == original.st_ino &&
	      appended.st_size == 0, "recovery accepts an empty reused inode");
	close(fd);
	check(umount(ROOT) == 0, "unmount reused v3 namespace");
	detach(loop);
	puts("VM: v3 live create and rename, stable inode keys, permissions, directory fsync and ENOSPC verified");
}

static void verify_retired_inode(void)
{
	int loop = attach("v3-retired", 1);
	struct stat st;
	int fd;

	check(mount(LOOP, ROOT, "compressfs", 0, NULL) == 0, "mount v3 with retired inode");
	DIR *dir = opendir(ROOT);
	struct dirent *entry;
	unsigned int names = 0;

	check(dir != NULL, "open v3 directory with retired inode");
	while ((entry = readdir(dir)))
		if (!strcmp(entry->d_name, "a") || !strcmp(entry->d_name, "c"))
			names++;
		else
			check(!strcmp(entry->d_name, ".") || !strcmp(entry->d_name, ".."),
			      "directory does not emit retired name");
	check(names == 2 && closedir(dir) == 0, "directory scan across retired key");
	check(open(ROOT "/b", O_RDONLY) < 0 && errno == ENOENT, "retired name hidden");
	check(stat(ROOT "/c", &st) == 0 && st.st_ino == 4, "later inode keeps its key");
	fd = open(ROOT "/b", O_CREAT | O_EXCL | O_RDWR, 0600);
	check(fd >= 0 && fstat(fd, &st) == 0 && st.st_ino == 5 && st.st_size == 0,
	      "recreation gets a fresh inode key and no old data");
	check(fchmod(fd, 0640) == 0, "metadata expansion preserves retired record");
	close(fd);
	check(umount(ROOT) == 0, "unmount v3 with retired inode");
	detach(loop);
	puts("VM: detached v3 removal preserves directory cookies and stable inode keys");
}

static struct space_stats wait_for_orphan_bytes(int root, unsigned long long logical)
{
	struct space_stats stats;

	for (unsigned int i = 0; i < 100; i++) {
		stats = space_stats(root);
		if (stats.logical == logical && !stats.retained)
			return stats;
		usleep(20000);
	}
	check(0, "closed orphans reaped and their blocks released while mounted");
	return stats;
}

static void verify_orphan_recompression(void)
{
	int loop = attach("v3-orphan-cold", 1);
	unsigned char *data = malloc(CHUNK);

	check(data && mount(LOOP, ROOT, "compressfs", 0, "recompress=60") == 0,
	      "mount the fixed-table orphan recompression fixture");
	memset(data, 'O', CHUNK);
	int orphan = open(ROOT "/orphan", O_CREAT | O_EXCL | O_RDWR, 0600);
	check(orphan >= 0 && write(orphan, data, CHUNK) == CHUNK && fsync(orphan) == 0 &&
	      unlink(ROOT "/orphan") == 0, "keep a raw orphan open");
	int live = open(ROOT "/live", O_CREAT | O_EXCL | O_RDWR, 0600);
	check(live >= 0 && write(live, data, CHUNK) == CHUNK && fsync(live) == 0 &&
	      space_stats(orphan).raw == 1 && space_stats(live).raw == 1,
	      "start with both orphaned and linked extents stored raw");
	check(mount(LOOP, ROOT, "compressfs", MS_REMOUNT, "recompress=1") == 0,
	      "enable the cold scan for the orphan fixture");
	for (int attempt = 0; attempt < 100 && !space_stats(live).zstd; attempt++)
		usleep(100000);
	check(space_stats(live).zstd == 1 && space_stats(orphan).raw == 1 &&
	      !space_stats(orphan).zstd, "compress a linked extent and leave the cold orphan raw");
	check_window(orphan, data, CHUNK, 0, 4096);
	close(live);
	close(orphan);
	free(data);
	check(umount(ROOT) == 0, "unmount the fixed-table orphan recompression fixture");
	if (getenv("compressfs_fsck"))
		expect_fsck_status("-n", 0);
	detach(loop);
}

static void verify_live_unlink(void)
{
	int loop = attach("v3-orphans", 1);
	int old, source, target, current;
	struct stat st;
	struct space_stats before, recovered;
	int root;

	check(mount(LOOP, ROOT, "compressfs", 0, "writeback,recompress=60") == 0,
	      "mount v3 orphan test");
	old = open(ROOT "/sample", O_CREAT | O_RDWR, 0600);
	check(old >= 0 && write(old, "old", 3) == 3, "stage original bytes");
	check(unlink(ROOT "/sample") == 0, "unlink drains staged bytes");
	check(fstat(old, &st) == 0 && st.st_nlink == 0 && st.st_size == 3,
	      "open inode survives unlink");
	check(open(ROOT "/sample", O_RDONLY) < 0 && errno == ENOENT, "unlinked name absent");
	check(pwrite(old, "new", 3, 0) == 3 && fsync(old) == 0, "write through orphan descriptor");
	check_window(old, (const unsigned char *)"new", 3, 0, 3);
	source = open(ROOT "/source", O_CREAT | O_RDWR, 0600);
	target = open(ROOT "/target", O_CREAT | O_RDWR, 0600);
	check(source >= 0 && target >= 0 && write(source, "src", 3) == 3 &&
	      write(target, "dst", 3) == 3, "populate replacement files");
	check(rename(ROOT "/source", ROOT "/target") == 0, "atomic replacement rename");
	check(fstat(target, &st) == 0 && st.st_nlink == 0, "replaced target is orphaned");
	check_window(target, (const unsigned char *)"dst", 3, 0, 3);
	current = open_file(ROOT "/target");
	check_window(current, (const unsigned char *)"src", 3, 0, 3);
	close(current);
	close(source);
	root = open_file(ROOT);
	before = space_stats(root);
	check(before.logical == 9, "open orphan payloads remain in the active snapshot");
	check(ioctl(root, FIFREEZE, 0) == 0, "freeze before final orphan close");
	close(target);
	usleep(300000);
	recovered = space_stats(root);
	check(recovered.sequence == before.sequence && recovered.logical == 9,
	      "frozen mount defers orphan cleanup");
	check(ioctl(root, FITHAW, 0) == 0, "thaw orphan cleanup");
	recovered = wait_for_orphan_bytes(root, 6);
	check(recovered.sequence > before.sequence, "closed target was retired");
	check_window(old, (const unsigned char *)"new", 3, 0, 3);
	close(old);
	before = wait_for_orphan_bytes(root, 3);
	close(root);
	check(umount(ROOT) == 0, "unmount after online orphan cleanup");
	check(mount(LOOP, ROOT, "compressfs", 0, NULL) == 0, "remount after orphan cleanup");
	root = open_file(ROOT);
	recovered = space_stats(root);
	close(root);
	check(recovered.sequence == before.sequence && recovered.logical == 3,
	      "online cleanup survived remount without a recovery commit");
	current = open_file(ROOT "/target");
	check_window(current, (const unsigned char *)"src", 3, 0, 3);
	close(current);
	check(open(ROOT "/sample", O_RDONLY) < 0 && errno == ENOENT &&
	      open(ROOT "/source", O_RDONLY) < 0 && errno == ENOENT,
	      "namespace survives orphan recovery");
	source = open(ROOT "/last-close", O_CREAT | O_EXCL | O_WRONLY, 0600);
	check(source >= 0 && write(source, "keep", 4) == 4 && close(source) == 0,
	      "seed file for orphan remount check");
	old = open_file(ROOT "/last-close");
	check(unlink(ROOT "/last-close") == 0, "orphan read-only descriptor");
	root = open_file(ROOT);
	before = space_stats(root);
	check(before.logical == 7 &&
	      mount(LOOP, ROOT, "compressfs", MS_REMOUNT | MS_RDONLY, NULL) < 0 &&
	      errno == EBUSY, "VFS refuses a read-only remount with an open orphan");
	check_window(old, (const unsigned char *)"keep", 4, 0, 4);
	close(old);
	recovered = wait_for_orphan_bytes(root, 3);
	check(recovered.sequence == before.sequence + 2, "last close releases orphan space");

	check(mount(LOOP, ROOT, "compressfs", MS_REMOUNT | MS_RDONLY, NULL) == 0 &&
	      mount(LOOP, ROOT, "compressfs", MS_REMOUNT, NULL) == 0,
	      "complete a read-only and writable remount cycle");
	source = open(ROOT "/last-close", O_CREAT | O_EXCL | O_RDWR, 0600);
	check(source >= 0 && write(source, "again", 5) == 5 &&
	      unlink(ROOT "/last-close") == 0, "unlink a new file after resuming writes");
	before = space_stats(root);
	check(before.logical == 8, "new open orphan retains data after remount");
	close(source);
	recovered = wait_for_orphan_bytes(root, 3);
	check(recovered.sequence == before.sequence + 2,
	      "resumed cleanup retires the orphan and rotates the older root");
	close(root);
	check(umount(ROOT) == 0, "unmount recovered orphan image");
	detach(loop);
	puts("VM: last-close orphan cleanup, surviving descriptors and durable replacement verified");
}

static void verify_orphan_space_reuse(void)
{
	int loop = attach("v3-orphan-full", 1);
	int fd, next;
	struct statfs space;

	check(mount(LOOP, ROOT, "compressfs", 0, NULL) == 0, "mount one-block v3");
	fd = open(ROOT "/sample", O_RDWR);
	next = open(ROOT "/next", O_RDWR);
	check(fd >= 0 && next >= 0 && write(fd, "old", 3) == 3, "fill only data block");
	check(unlink(ROOT "/sample") == 0, "unlink on full filesystem");
	check(write(next, "new", 3) < 0 && errno == ENOSPC, "open orphan pins last block");
	close(fd);

	for (unsigned int i = 0; i < 100; i++) {
		check(fstatfs(next, &space) == 0, "poll orphan free space");
		if (space.f_bavail)
			break;
		usleep(20000);
	}
	check(space.f_bavail == 1, "retire and rotate last orphan block");
	check(write(next, "new", 3) == 3 && fsync(next) == 0, "reuse orphan block");
	check_window(next, (const unsigned char *)"new", 3, 0, 3);
	close(next);
	check(umount(ROOT) == 0, "unmount reused orphan block image");
	detach(loop);
	loop = attach("v3-orphan-rotation", 1);
	check(checkpoint_sequence(loop) == 2, "start at interrupted orphan rotation");
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0,
	      "read-only mount of interrupted rotation");
	check(open(ROOT "/sample", O_RDONLY) < 0 && errno == ENOENT,
	      "retired name stays absent");
	check(umount(ROOT) == 0 && checkpoint_sequence(loop) == 2,
	      "read-only recovery leaves disk untouched");
	check(mount(LOOP, ROOT, "compressfs", 0, NULL) == 0 &&
	      checkpoint_sequence(loop) == 3, "writable mount finishes orphan rotation");
	next = open(ROOT "/next", O_RDWR);
	check(next >= 0 && fstatfs(next, &space) == 0 && space.f_bavail == 1 &&
	      write(next, "new", 3) == 3, "reuse block after interrupted rotation");
	close(next);
	check(umount(ROOT) == 0, "unmount recovered rotation image");
	detach(loop);
	puts("VM: orphan cleanup releases pinned space even on a full device");
}

static void verify_nested_directories(void)
{
	int loop = attach("v3-nested", 1);
	int fd, removed, dst;
	struct stat st, parent;
	DIR *dir;
	struct dirent *entry;
	unsigned int names = 0;

	check(mount(LOOP, ROOT, "compressfs", 0, NULL) == 0, "mount nested namespace");
	fd = open_file(ROOT "/outer/shared");
	check_window(fd, (const unsigned char *)"offline child", 13, 0, 13);
	close(fd);
	check(mkdir(ROOT "/outer/inner", 0750) == 0, "create nested directory");
	check(stat(ROOT "/outer", &parent) == 0 && parent.st_nlink == 3,
	      "parent directory link count");
	fd = open(ROOT "/outer/inner/shared", O_CREAT | O_RDWR, 0600);
	check(fd >= 0 && write(fd, "nested child", 12) == 12, "write nested child");
	close(fd);
	check(rename(ROOT "/outer/inner/shared", ROOT "/outer/inner/result") == 0,
	      "rename nested regular file");
	check(stat(ROOT "/outer/inner/..", &st) == 0 && st.st_ino == parent.st_ino,
	      "resolve nested parent");
	dir = opendir(ROOT "/outer");
	check(dir != NULL, "open nested directory");
	while ((entry = readdir(dir))) {
		if (!strcmp(entry->d_name, "inner") && entry->d_type == DT_DIR)
			names |= 1;
		else if (!strcmp(entry->d_name, "shared") && entry->d_type == DT_REG)
			names |= 2;
		else
			check(!strcmp(entry->d_name, ".") || !strcmp(entry->d_name, ".."),
			      "readdir only emits immediate children");
	}
	check(names == 3 && closedir(dir) == 0, "nested readdir");
	check(rmdir(ROOT "/outer/inner") < 0 && errno == ENOTEMPTY, "nonempty rmdir");
	check(rename(ROOT "/outer", ROOT "/outer/inner/cycle") < 0 && errno == EINVAL,
	      "reject directory ancestry cycle");
	check(mkdir(ROOT "/destination", 0755) == 0, "create move destination");
	check(mkdir(ROOT "/destination/empty", 0755) == 0, "create replacement directory");
	check(rename(ROOT "/destination/empty", ROOT "/outer/inner") < 0 &&
	      errno == ENOTEMPTY, "reject replacement of a nonempty directory");
	removed = open_file(ROOT "/destination/empty");
	check(rename(ROOT "/outer/inner", ROOT "/destination/empty") == 0,
	      "cross-directory replacement of empty directory");
	check(fstat(removed, &st) == 0 && st.st_nlink == 0,
	      "replaced directory descriptor remains valid");
	close(removed);
	check(stat(ROOT "/outer", &parent) == 0 && parent.st_nlink == 2 &&
	      stat(ROOT "/destination", &st) == 0 && st.st_nlink == 3,
	      "cross-directory replacement link counts");
	check(rename(ROOT "/destination/empty/result", ROOT "/outer/moved") == 0,
	      "cross-directory regular file rename");
	check(syscall(SYS_renameat2, AT_FDCWD, ROOT "/destination/empty",
		      AT_FDCWD, ROOT "/outer/shared", RENAME_EXCHANGE) == 0,
	      "cross-directory exchange of a directory and a file");
	check(stat(ROOT "/outer", &parent) == 0 && parent.st_nlink == 3 &&
	      stat(ROOT "/destination", &st) == 0 && st.st_nlink == 2,
	      "cross-directory exchange link counts");
	removed = open_file(ROOT "/outer/shared");
	check(rmdir(ROOT "/outer/shared") == 0 && fstat(removed, &st) == 0 &&
	      st.st_nlink == 0, "rmdir preserves open directory descriptor");
	dst = openat(removed, "no-child", O_CREAT | O_RDWR, 0600);
	check(dst < 0 && errno == ENOENT, "cannot create children in removed directory");
	close(removed);
	check(stat(ROOT "/outer", &parent) == 0 && parent.st_nlink == 2,
	      "rmdir updates parent link count");
	check(umount(ROOT) == 0, "unmount nested namespace");
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0, "reopen nested namespace");
	check(stat(ROOT "/outer", &st) == 0 && st.st_nlink == 2 && st.st_ino == parent.st_ino,
	      "persistent nested link count and inode");
	fd = open_file(ROOT "/outer/moved");
	check_window(fd, (const unsigned char *)"nested child", 12, 0, 12);
	close(fd);
	fd = open_file(ROOT "/destination/empty");
	check_window(fd, (const unsigned char *)"offline child", 13, 0, 13);
	close(fd);
	check(umount(ROOT) == 0, "unmount reopened directories");
	detach(loop);
	puts("VM: nested directories, rmdir, cross-directory rename and exchange verified");
}

static void verify_tail_backfill(void)
{
	int loop = attach("v3-tail-backfill", 1);
	size_t len = 2 * CHUNK + 1;
	unsigned char *payload = malloc(len);
	struct statfs space;
	int fd;

	check(payload != NULL, "allocate tail-backfill payload");
	memset(payload, 'A', len);
	payload[len - 1] = 'T';
	check(mount(LOOP, ROOT, "compressfs", 0, NULL) == 0, "mount tail-backfill image");
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0 && fstatfs(fd, &space) == 0 && space.f_bavail == 65,
	      "two full chunks and one earlier free block");
	check(write(fd, payload, len) == (ssize_t)len, "short tail backfills earlier gap");
	check(fstatfs(fd, &space) == 0 && !space.f_bavail, "tail consumes last free block");
	check_window(fd, payload, len, 2 * CHUNK - 2, 3);
	close(fd);
	check(umount(ROOT) == 0, "unmount tail-backfill image");
	detach(loop);
	free(payload);
	puts("VM: batch allocation backfills the short tail into an earlier gap");
}

static void verify_payload_repair(void)
{
	int loop = attach("v2-repaired-new-payload-damaged", 0);
	int fd;

	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0,
	      "mount copy recovered from damaged payload");
	fd = open_file(ROOT "/sample");
	check_window(fd, (const unsigned char *)"older data", 10, 0, 10);
	close(fd);
	check(umount(ROOT) == 0, "unmount payload repair");
	detach(loop);
	puts("VM: fsck recovers a complete older checkpoint after payload damage");
}

static void verify_grown_image(void)
{
	int loop = attach("v2-grown", 1);
	int fd;
	struct statfs space;

	check(mount(LOOP, ROOT, "compressfs", 0, NULL) == 0, "mount grown image");
	check(checkpoint_sequence(loop) == 2, "grow preserves latest generation");
	check(statfs(ROOT, &space) == 0 && space.f_bavail == 1,
	      "grow preserves both roots and adds one free block");
	fd = open_file(ROOT "/sample");
	check_window(fd, (const unsigned char *)"new", 3, 0, 3);
	close(fd);
	fd = open(ROOT "/extra", O_RDWR);
	check(fd >= 0 && write(fd, "added", 5) == 5 && fsync(fd) == 0,
	      "write to the newly added block");
	check_window(fd, (const unsigned char *)"added", 5, 0, 5);
	close(fd);
	check(umount(ROOT) == 0, "unmount grown image");
	detach(loop);
	puts("VM: grown image preserves retained checkpoints and uses added space");
}

static void verify_paged_hot_writes(void)
{
	unsigned char *expected = malloc(CHUNK);
	int fd, root, loop;

	check(expected != NULL, "allocate paged hot-write fixture");
	memset(expected, 'H', CHUNK);
	loop = attach("paged-hot-write", 1);
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations,recompress=1") == 0,
	      "mount paged image for deferred compression");
	fd = open(ROOT "/sample", O_RDWR);
	root = open_file(ROOT);
	check(fd >= 0 && pwrite(fd, expected, CHUNK, 0) == CHUNK && fsync(fd) == 0 &&
	      report_metric(fd, STATS_XATTR, "raw_extents") == 1 &&
	      !io_metric(root, "encode_attempts") &&
	      io_metric(root, "paged_raw_deferrals") == 1 &&
	      io_metric(root, "paged_raw_deferred_bytes") == CHUNK,
	      "hot paged write accounts for skipping foreground Zstd");
	for (int i = 0; i < 15; i++) {
		check_window(fd, expected, CHUNK, i, 1);
		check(!io_metric(root, "level10_commits"), "hot paged extent stays raw");
		usleep(100000);
	}
	for (int i = 0; i < 100 && !io_metric(root, "level10_commits"); i++)
		usleep(100000);
	check(io_metric(root, "level10_commits") == 1 &&
	      report_metric(fd, STATS_XATTR, "zstd_extents") == 1 &&
	      report_metric(fd, STATS_XATTR, "sequence") == 2,
	      "paged worker compresses the newly written extent after it becomes cold");
	for (size_t offset = 0; offset < CHUNK; offset += 4096)
		check_window(fd, expected, CHUNK, offset, 4096);
	close(root);
	close(fd);
	check(umount(ROOT) == 0, "unmount deferred compression fixture");
	if (getenv("compressfs_fsck"))
		expect_fsck_status("-n", 0);
	detach(loop);

	loop = attach("paged-write-pressure", 1);
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations,recompress=1") == 0,
	      "mount paged image without room for a raw chunk");
	fd = open(ROOT "/sample", O_RDWR);
	root = open_file(ROOT);
	check(fd >= 0 && pwrite(fd, expected, CHUNK, 0) == CHUNK && fsync(fd) == 0 &&
	      report_metric(fd, STATS_XATTR, "zstd_extents") == 1 &&
	      io_metric(root, "encode_attempts") == 1 && !io_metric(root, "level10_commits") &&
	      !io_metric(root, "paged_raw_deferrals") && !io_metric(root, "paged_raw_deferred_bytes"),
	      "paged write compresses synchronously under space pressure");
	close(root);
	close(fd);
	check(umount(ROOT) == 0, "unmount paged write-pressure fixture");
	if (getenv("compressfs_fsck"))
		expect_fsck_status("-n", 0);
	detach(loop);
	free(expected);
	puts("VM: paged hot writes defer compression and low-space writes compress inline");
}

static void verify_paged_level19(void)
{
	const char *path = ROOT "/v2-level19";
	struct stat before, after;
	int loop = attach("paged-cold-level19", 1);
	unsigned char *expected = malloc(CHUNK);
	int source, fd, root;

	check(expected != NULL, "allocate expected paged level-19 data");
	source = open_file("/fixtures/v2-level19");
	check(read(source, expected, CHUNK) == CHUNK, "read level-19 source fixture");
	close(source);
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations,recompress=1") == 0,
	      "mount paged level-10 frame for stronger cold recompression");
	fd = open_file(path);
	root = open_file(ROOT);
	check(fstat(fd, &before) == 0 && before.st_blocks > 8 &&
	      report_metric(fd, STATS_XATTR, "zstd_extents") == 1,
	      "paged level-19 fixture starts with a multiblock Zstd frame");
	for (int i = 0; i < 16; i++) {
		check_window(fd, expected, CHUNK, i, 1);
		check(!io_metric(root, "level19_commits"), "demand reads keep paged data hot");
		usleep(100000);
	}
	for (int i = 0; i < 100 && !io_metric(root, "level19_commits"); i++)
		usleep(100000);
	check(io_metric(root, "level19_commits") == 1 &&
	      !io_metric(root, "level10_commits") && fstat(fd, &after) == 0 &&
	      after.st_blocks < before.st_blocks && after.st_size == before.st_size &&
	      report_metric(fd, STATS_XATTR, "sequence") == 1,
	      "cold level-19 publication shrinks the paged Zstd allocation");
	uint64_t background_workspace = io_metric(root, "encode_workspace_bytes");
	check(background_workspace > 0 && io_metric(root, "encode_workspace_allocs") == 1,
	      "account for the background workspace");
	check(mount(NULL, ROOT, "compressfs", MS_REMOUNT, "recompress=0") == 0,
	      "pause the worker before checking foreground workspace accounting");
	close(fd);
	fd = open(path, O_RDWR);
	check(fd >= 0 && pwrite(fd, expected, CHUNK, CHUNK) == CHUNK && fsync(fd) == 0,
	      "allocate the foreground workspace alongside the retained background workspace");
	uint64_t combined_workspace = io_metric(root, "encode_workspace_bytes");
	check(combined_workspace > background_workspace &&
	      io_metric(root, "encode_workspace_allocs") == 2,
	      "account for both workspaces");
	check(pwrite(fd, expected, CHUNK, CHUNK) == CHUNK && fsync(fd) == 0 &&
	      io_metric(root, "encode_workspace_bytes") == combined_workspace &&
	      io_metric(root, "encode_workspace_allocs") == 2,
	      "reusing foreground workspace alongside the worker does not count as allocation");
	close(root);
	close(fd);
	check(umount(ROOT) == 0, "unmount paged level-19 writer");
	if (getenv("compressfs_fsck"))
		expect_fsck_status("-n", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "remount verified level-19 frame");
	fd = open_file(path);
	for (size_t offset = 0; offset < CHUNK; offset += 4096)
		check_window(fd, expected, CHUNK, offset, 4096);
	close(fd);
	check(umount(ROOT) == 0, "unmount paged level-19 readback");
	detach(loop);
	free(expected);
	puts("VM: paged level-19 compression waits for cold data and persists");
}

static void verify_indexed_level19(void)
{
	const char *path = ROOT "/v2-level19";
	struct stat before, after, reopened;
	unsigned char *expected = malloc(CHUNK);
	int loop = attach("indexed-cold-level19", 1);
	int source = open_file("/fixtures/v2-level19");

	check(expected && read(source, expected, CHUNK) == CHUNK,
	      "read indexed level-19 source");
	close(source);
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations,recompress=1") == 0,
	      "mount indexed level-10 frame for stronger compression");
	int fd = open_file(path);
	int root = open_file(ROOT);

	check(fstat(fd, &before) == 0 && before.st_blocks > 8 &&
	      report_metric(fd, STATS_XATTR, "zstd_extents") == 1,
	      "indexed fixture starts with a multiblock Zstd frame");
	for (int attempt = 0; attempt < 16; attempt++) {
		check_window(fd, expected, CHUNK, attempt, 1);
		check(!io_metric(root, "level19_commits"), "demand reads keep the indexed frame hot");
		usleep(100000);
	}
	for (int attempt = 0; attempt < 100 && !io_metric(root, "level19_commits"); attempt++)
		usleep(100000);
	check(io_metric(root, "level19_commits") == 1 && !io_metric(root, "level10_commits") &&
	      fstat(fd, &after) == 0 && after.st_blocks < before.st_blocks &&
	      after.st_size == before.st_size && report_metric(fd, STATS_XATTR, "sequence") == 1,
	      "level-19 reduces the allocation of an existing indexed Zstd frame");
	close(fd);
	close(root);
	check(umount(ROOT) == 0, "unmount after indexed level-19 checkpoint");
	if (getenv("compressfs_fsck"))
		expect_fsck_status("-n", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "remount the indexed level-19 checkpoint");
	fd = open_file(path);
	check(fstat(fd, &reopened) == 0 && reopened.st_blocks == after.st_blocks,
	      "reopen the smaller indexed allocation");
	for (size_t offset = 0; offset < CHUNK; offset += 8192)
		check_window(fd, expected, CHUNK, offset, 8192);
	close(fd);
	free(expected);
	check(umount(ROOT) == 0, "unmount verified indexed level-19 volume");
	detach(loop);
	puts("VM: indexed level-19 recompression saves blocks and survives remount");
}

static void verify_indexed_fiemap(int fd)
{
	struct fiemap *map = calloc(1, sizeof(*map) + 3 * sizeof(struct fiemap_extent));

	check(map != NULL, "allocate indexed FIEMAP result");
	map->fm_length = UINT64_MAX;
	map->fm_flags = FIEMAP_FLAG_SYNC;
	check(ioctl(fd, FS_IOC_FIEMAP, map) == 0 && map->fm_mapped_extents == 3,
	      "indexed FIEMAP counts mapped chunks across a sparse file");

	map->fm_extent_count = 1;
	check(ioctl(fd, FS_IOC_FIEMAP, map) == 0 && map->fm_mapped_extents == 1 &&
	      map->fm_extents[0].fe_logical == 0 && map->fm_extents[0].fe_length == CHUNK &&
	      (map->fm_extents[0].fe_flags & FIEMAP_EXTENT_ENCODED) &&
	      !(map->fm_extents[0].fe_flags & FIEMAP_EXTENT_LAST),
	      "bounded indexed FIEMAP reports encoding and preserves continuation");

	map->fm_start = CHUNK + 1;
	map->fm_extent_count = 3;
	check(ioctl(fd, FS_IOC_FIEMAP, map) == 0 && map->fm_mapped_extents == 2 &&
	      map->fm_extents[0].fe_logical == CHUNK && map->fm_extents[0].fe_length == CHUNK &&
	      (map->fm_extents[0].fe_flags & FIEMAP_EXTENT_ENCODED) &&
	      map->fm_extents[1].fe_logical == 3 * CHUNK && map->fm_extents[1].fe_length == 3 &&
	      (map->fm_extents[1].fe_flags & FIEMAP_EXTENT_NOT_ALIGNED) &&
	      !(map->fm_extents[1].fe_flags & FIEMAP_EXTENT_ENCODED) &&
	      (map->fm_extents[1].fe_flags & FIEMAP_EXTENT_LAST),
	      "indexed FIEMAP skips holes and marks the final visible extent");
	map->fm_length = 1;
	check(ioctl(fd, FS_IOC_FIEMAP, map) == 0 && map->fm_mapped_extents == 1 &&
	      map->fm_extents[0].fe_logical == CHUNK && map->fm_extents[0].fe_length == CHUNK &&
	      (map->fm_extents[0].fe_flags & FIEMAP_EXTENT_ENCODED) &&
	      !(map->fm_extents[0].fe_flags & FIEMAP_EXTENT_LAST),
	      "a narrow FIEMAP query returns the whole compressed extent without marking it last");
	map->fm_start = 3 * CHUNK + 1;
	check(ioctl(fd, FS_IOC_FIEMAP, map) == 0 && map->fm_mapped_extents == 1 &&
	      map->fm_extents[0].fe_logical == 3 * CHUNK && map->fm_extents[0].fe_length == 3 &&
	      (map->fm_extents[0].fe_flags & FIEMAP_EXTENT_LAST),
	      "a narrow FIEMAP query marks the final extent when it intersects only one byte");
	free(map);
}

static void verify_indexed_unaligned_batch(void)
{
	const size_t size = 16 * CHUNK;
	unsigned char *data = malloc(size);
	struct stat info;
	int fd, root;
	unsigned long long sequence;

	check(data != NULL, "allocate indexed unaligned write pattern");
	for (size_t offset = 0; offset < size; offset += CHUNK)
		memset(data + offset, 'A' + offset / CHUNK, CHUNK);
	data[0] = 'n';
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount indexed volume for an unaligned multi-batch write");
	root = open_file(ROOT);
	sequence = report_metric(root, STATS_XATTR, "sequence");
	fd = open(ROOT "/container/alias", O_RDWR);
	check(fd >= 0 && pwrite(fd, data + 1, size - 1, 1) == size - 1 && fsync(fd) == 0,
	      "write through two indexed batch boundaries from an unaligned offset");
	check(report_metric(root, STATS_XATTR, "sequence") == sequence + 2,
	      "use one short first batch and one full subsequent batch");
	close(fd);
	close(root);
	check(umount(ROOT) == 0 &&
	      mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "remount the indexed unaligned write");
	fd = open_file(ROOT "/container/alias");
	check(fstat(fd, &info) == 0 && info.st_size == size, "verify unaligned indexed file size");
	for (size_t offset = 0; offset < size; offset += 8192)
		check_window(fd, data, size, offset, 8192);
	close(fd);
	check(umount(ROOT) == 0, "unmount the verified unaligned indexed write");
	if (getenv("compressfs_fsck"))
		expect_fsck_status("-n", 0);
	free(data);
	puts("VM: indexed unaligned write used two checkpoints and survived remount");
}

static void verify_indexed(void)
{
	int loop = attach("indexed", 1);
	int fd, nested;
	struct stat left, right;
	unsigned char bytes[8];

	check(mount(LOOP, ROOT, "compressfs", 0, NULL) == 0 && umount(ROOT) == 0,
	      "mount indexed writable with default allocation verification");
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations,pair_readahead") == 0,
	      "mount formatter-generated indexed image");
	struct statfs space;
	check(statfs(ROOT, &space) == 0 && space.f_bfree == 7 && !space.f_bavail,
	      "verified indexed mount reports free space without making it writable");
	list(ROOT, 27);
	list(ROOT "/empty-dir", 19);
	fd = open_file(ROOT "/sample");
	verify_indexed_fiemap(fd);
	int sparse_root = open_file(ROOT);
	check(posix_fadvise(fd, 2 * CHUNK - 4096, 8192, POSIX_FADV_WILLNEED) == 0 &&
	      !io_metric(sparse_root, "readahead_pairs"),
	      "indexed readahead skips a hole after a short extent");
	close(sparse_root);
	nested = open_file(ROOT "/empty-dir/sample");
	verify_compression_attribute(fd, true);
	verify_compression_attribute(nested, false);
	verify_extent_attribute(fd, 3);
	verify_extent_attribute(nested, 1);
	check(fstat(fd, &left) == 0 && fstat(nested, &right) == 0 &&
	      left.st_ino != right.st_ino && left.st_size == 3 * CHUNK + 3 &&
	      (left.st_mode & 0777) == 0640 && right.st_size == 6,
	      "indexed files keep distinct identities, size, and permissions");
	check(pread(fd, bytes, sizeof(bytes), CHUNK - 4) == sizeof(bytes) &&
	      !memcmp(bytes, "ZZZZtail", sizeof(bytes)),
	      "indexed read crosses a compressed chunk boundary");
	check(pread(nested, bytes, sizeof(bytes), 0) == 6 && !memcmp(bytes, "nested", 6),
	      "indexed lookup resolves the nested file with the same name");
	check(lseek(fd, -1, SEEK_DATA) < 0 && errno == EINVAL &&
	      lseek(fd, 0, SEEK_HOLE) == 2 * CHUNK &&
	      lseek(fd, 2 * CHUNK, SEEK_DATA) == 3 * CHUNK &&
	      lseek(fd, 3 * CHUNK, SEEK_HOLE) == 3 * CHUNK + 3,
	      "indexed sparse seek reports holes and the next data range");
	check(lseek(fd, 3 * CHUNK + 3, SEEK_DATA) < 0 && errno == ENXIO &&
	      lseek(nested, 0, SEEK_HOLE) == 6,
	      "indexed sparse seek ends at the owning inode's EOF");
	int root = open_file(ROOT);
	check(report_metric(root, STATS_XATTR, "format") == 6 &&
	      report_metric(root, STATS_XATTR, "free_data_bytes") == 7 * 4096 &&
	      report_metric(root, STATS_XATTR, "mapped_bytes") == 2 * CHUNK + 9 &&
	      report_metric(fd, STATS_XATTR, "zstd_extents") == 2 &&
	      report_metric(nested, STATS_XATTR, "zstd_extents") == 0 &&
	      report_metric(nested, STATS_XATTR, "mapped_bytes") == 6,
	      "indexed allocation accounting distinguishes the volume and individual files");
	close(root);
	if (getenv("compressfs_fsck")) {
		for (int sample = 0; sample < 2; sample++) {
			pid_t child = fork();
			int status;

			check(child >= 0, "fork indexed stats collector");
			if (!child) {
				execl("/cfsstat", "cfsstat", sample ? "--record-file" : "--record",
				      "/indexed.sqlite", sample ? ROOT "/empty-dir/sample" : ROOT, NULL);
				_exit(127);
			}
			check(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
			      WEXITSTATUS(status) == 0, "record indexed accounting");
		}
	}
	close(nested);
	close(fd);
	check(umount(ROOT) == 0, "unmount indexed image");
	if (getenv("compressfs_fsck")) {
		expect_fsck_status("-n", 0);
		char *line = NULL;
		size_t capacity = 0;

		export_stats("/indexed.sqlite", "/indexed.jsonl", false);
		FILE *history = fopen("/indexed.jsonl", "r");

		check(history && getline(&line, &capacity, history) > 0 &&
		      strstr(line, "\"format\":\"6\"") && strstr(line, "\"free_data_bytes\":\"28672\""),
		      "indexed volume accounting survives SQLite history export");
		check(getline(&line, &capacity, history) > 0 &&
		      strstr(line, "\"mapped_bytes\":\"6\"") && strstr(line, "\"io\":{}"),
		      "indexed per-file accounting survives SQLite history export");
		free(line);
		fclose(history);
	}
	detach(loop);
	loop = attach("indexed-degraded", 1);
	check(mount(LOOP, ROOT, "compressfs", 0, NULL) < 0 &&
	      errno == EUCLEAN, "degraded indexed checkpoints refuse writable mounts");
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "verify the surviving indexed checkpoint on a read-only mount");
	root = open_file(ROOT);
	char report[4096];
	ssize_t report_len = fgetxattr(root, STATS_XATTR, report, sizeof(report) - 1);
	check(report_len > 0 && (size_t)report_len < sizeof(report), "read degraded indexed accounting");
	report[report_len] = 0;
	printf("VM: degraded indexed space report\n%s", report);
	check(strstr(report, "checkpoint_degraded=1\n") && strstr(report, "zstd_extents=2\n") &&
	      report_metric(root, STATS_XATTR, "backing_device_bytes") == 69632 &&
	      report_metric(root, STATS_XATTR, "filesystem_bytes") == 65536 &&
	      report_metric(root, STATS_XATTR, "growable_bytes") == 0 &&
	      !strstr(report, "free_data_bytes=") && !strstr(report, "retained_only_bytes=") &&
	      statfs(ROOT, &space) == 0 && !space.f_bfree && !space.f_bavail,
	      "degraded indexed accounting verifies payload metadata and omits free-space estimates");
	fd = open_file(ROOT "/sample");
	check(pread(fd, bytes, sizeof(bytes), CHUNK - 4) == sizeof(bytes) &&
	      !memcmp(bytes, "ZZZZtail", sizeof(bytes)), "read through the surviving indexed checkpoint");
	close(fd);
	close(root);
	check(umount(ROOT) == 0, "unmount degraded indexed image");
	if (getenv("compressfs_fsck")) {
		expect_fsck_status("-n", 4);
		inspect_device("--indexed", LOOP, NULL, report, sizeof(report));
		check(metric_value(report, "growable_bytes") == 0,
		      "offline inspection withholds growth until indexed repair");
		expect_device_maintenance_format(LOOP, "grow", "--indexed", NULL, 1);
	}
	detach(loop);
	reject_mount("indexed-unsupported-fields", MS_RDONLY, EOPNOTSUPP);
	reject_mount("indexed-unsupported-fields", 0, EOPNOTSUPP);
	loop = attach("indexed-bad-owner", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) < 0 && errno == EUCLEAN,
	      "reject invalid indexed ownership with a valid inode-page checksum");
	if (getenv("compressfs_fsck"))
		expect_fsck_status("-n", 4);
	detach(loop);
	loop = attach("indexed-bad-allocation", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations") < 0 &&
	      errno == EUCLEAN, "reject incorrect indexed inode allocation totals");
	if (getenv("compressfs_fsck"))
		expect_fsck_status("-n", 4);
	detach(loop);
	loop = attach("indexed-payload-metadata-overlap", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations") < 0 &&
	      errno == EUCLEAN, "reject overlap between sorted payload and metadata claims");
	if (getenv("compressfs_fsck"))
		expect_fsck_status("-n", 4);
	detach(loop);
	loop = attach("indexed-bad-directory", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) < 0 && errno == EUCLEAN,
	      "reject a damaged indexed directory page");
	detach(loop);
	puts("VM: indexed nested directory and compressed reads verified");

	loop = attach("indexed-pair-after-hole", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "pair_readahead") == 0,
	      "mount indexed readahead fixture with a leading hole");
	fd = open_file(ROOT "/sample");
	root = open_file(ROOT);
	check(posix_fadvise(fd, 0, 0, POSIX_FADV_SEQUENTIAL) == 0 &&
	      posix_fadvise(fd, CHUNK - 4096, CHUNK + 8192, POSIX_FADV_WILLNEED) == 0 &&
	      io_metric(root, "readahead_pairs") == 1,
	      "pair adjacent indexed extents after a leading hole in the same readahead window");
	check(pread(fd, bytes, sizeof(bytes), 2 * CHUNK - 4) == sizeof(bytes) &&
	      !memcmp(bytes, "AAAABBBB", sizeof(bytes)), "read the indexed pair after the hole");
	close(root);
	close(fd);
	check(umount(ROOT) == 0, "unmount indexed readahead fixture with a leading hole");
	detach(loop);

	loop = attach("indexed-branched", 1);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "mount branched indexed image");
	check(statfs(ROOT, &space) == 0 && space.f_blocks == 2 * 1048576 / 4096,
	      "indexed mount uses the grown checkpoint capacity");
	DIR *dir = opendir(ROOT);
	struct dirent *entry;
	unsigned int files = 0;
	check(dir != NULL, "open branched directory");
	errno = 0;
	while ((entry = readdir(dir)))
		files += entry->d_type == DT_REG;
	check(errno == 0 && files == 250, "iterate across branched directory leaves");
	closedir(dir);
	char path[sizeof(ROOT "/0249-") + 250];
	memcpy(path, ROOT "/0249-", sizeof(ROOT "/0249-") - 1);
	memset(path + sizeof(ROOT "/0249-") - 1, 'x', 250);
	path[sizeof(path) - 1] = '\0';
	fd = open_file(path);
	check(fstat(fd, &left) == 0 && left.st_ino == 251 && (left.st_mode & 0777) == 0600 &&
	      pread(fd, bytes, sizeof(bytes), CHUNK - 4) == sizeof(bytes) &&
	      !memcmp(bytes, "WWWWlast", sizeof(bytes)),
	      "lookup a 255-byte name in the final namespace leaf and decompress its file");
	close(fd);
	check(umount(ROOT) == 0, "unmount branched indexed image");
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount a verified indexed namespace for writes");
	fd = open(path, O_RDWR);
	check(fd >= 0, "open indexed file for writes");
	root = open_file(ROOT);
	uint64_t sequence = report_metric(root, STATS_XATTR, "sequence");
	char overlong[sizeof(path) + 1];
	memcpy(overlong, path, sizeof(path) - 1);
	overlong[sizeof(path) - 1] = 'x';
	overlong[sizeof(path)] = '\0';
	check(stat(overlong, &left) < 0 && errno == ENAMETOOLONG &&
	      open(overlong, O_CREAT | O_EXCL | O_RDWR, 0600) < 0 && errno == ENAMETOOLONG &&
	      rename(path, overlong) < 0 && errno == ENAMETOOLONG &&
	      report_metric(root, STATS_XATTR, "sequence") == sequence,
	      "indexed lookup, create and rename reject a 256-byte name without a checkpoint");
	check(chmod(path, 0644) == 0 && fsync(fd) == 0 &&
	      fstat(fd, &left) == 0 && (left.st_mode & 0777) == 0644 &&
	      report_metric(root, STATS_XATTR, "sequence") == sequence + 1,
	      "live chmod publishes and updates an existing indexed inode");
	check(io_metric(root, "write_windows") == 2,
	      "indexed chmod batches the inode leaf and branch before the slot write");
	check(io_metric(root, "indexed_validation_calls") == 1 &&
	      io_metric(root, "indexed_validation_ns") > 0 &&
	      io_metric(root, "checkpoint_io_calls") == 1 &&
	      io_metric(root, "checkpoint_io_ns") > 0,
	      "indexed accounting separates layout verification from checkpoint I/O");
	printf("VM: indexed 251-inode chmod validation %llu ns, checkpoint I/O %llu ns\n",
	       io_metric(root, "indexed_validation_ns"), io_metric(root, "checkpoint_io_ns"));
	uint64_t retained_metadata = report_metric(root, STATS_XATTR, "retained_metadata_bytes");
	check(retained_metadata == 2 * 4096 &&
	      !report_metric(root, STATS_XATTR, "retained_payload_bytes") &&
	      report_metric(root, STATS_XATTR, "retained_only_bytes") == retained_metadata,
	      "indexed chmod retains the older inode leaf and branch in mounted accounting");
	usleep(20000);
	uint64_t unlocked = io_metric(root, "indexed_attr_write_unlocked_calls");
	uint64_t locked_write_ns = io_metric(root, "indexed_prepare_write_ns");
	check(chmod(path, 0644) == 0 && report_metric(root, STATS_XATTR, "sequence") == sequence + 2,
	      "unchanged indexed mode checkpoints the updated ctime");
	check(io_metric(root, "indexed_attr_write_unlocked_calls") == unlocked + 1 &&
	      io_metric(root, "indexed_attr_write_unlocked_ns") > 0 &&
	      io_metric(root, "indexed_prepare_write_ns") == locked_write_ns,
	      "indexed chmod writes the private inode batch outside the snapshot lock");
	check(pread(fd, bytes, sizeof(bytes), CHUNK - 4) == sizeof(bytes) &&
	      !memcmp(bytes, "WWWWlast", sizeof(bytes)), "indexed chmod preserves open file data");
	check(pwrite(fd, "XXla", 4, CHUNK - 2) == 4 &&
	      pread(fd, bytes, sizeof(bytes), CHUNK - 4) == sizeof(bytes) &&
	      !memcmp(bytes, "WWXXlast", sizeof(bytes)),
	      "indexed partial overwrite preserves neighboring bytes across the chunk boundary");
	check(pwrite(fd, "far", 3, 3 * CHUNK) == 3 && fsync(fd) == 0 &&
	      lseek(fd, 2 * CHUNK, SEEK_DATA) == 3 * CHUNK &&
	      fstat(fd, &left) == 0 && left.st_size == 3 * CHUNK + 3 &&
	      left.st_blocks == 24 && report_metric(fd, STATS_XATTR, "zstd_extents") == 1,
	      "indexed write inserts a sparse compressed-file extent and updates stat");
	char other_path[sizeof(path)];
	memcpy(other_path, path, sizeof(path));
	memcpy(other_path + sizeof(ROOT "/") - 1, "0000", 4);
	int other_fd = open(other_path, O_RDWR);
	check(other_fd >= 0 && write(other_fd, "other", 5) == 5 && fsync(other_fd) == 0,
	      "indexed writes can target two different inode keys");
	close(other_fd);
	close(root);
	close(fd);
	check(umount(ROOT) == 0, "unmount after indexed chmod");
	if (getenv("compressfs_fsck"))
		expect_fsck_status("-n", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0 &&
	      stat(path, &left) == 0 && (left.st_mode & 0777) == 0644,
	      "indexed chmod persists across remount");
	fd = open_file(path);
	other_fd = open_file(other_path);
	check(pread(fd, bytes, sizeof(bytes), CHUNK - 4) == sizeof(bytes) &&
	      !memcmp(bytes, "WWXXlast", sizeof(bytes)) &&
	      pread(fd, bytes, sizeof(bytes), 3 * CHUNK) == 3 && !memcmp(bytes, "far", 3) &&
	      pread(other_fd, bytes, sizeof(bytes), 0) == 5 && !memcmp(bytes, "other", 5),
	      "both indexed files keep independently written bytes after remount");
	close(other_fd);
	close(fd);
	check(umount(ROOT) == 0, "unmount after verifying indexed chmod persistence");
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount indexed volume for truncate");
	fd = open(path, O_RDWR);
	other_fd = open(other_path, O_RDWR);
	root = open_file(ROOT);
	uint64_t removal_walk = io_metric(root, "indexed_prepare_inode_walk_ns");
	check(fd >= 0 && other_fd >= 0 && ftruncate(other_fd, 0) == 0 &&
	      fstat(other_fd, &right) == 0 && !right.st_size && !right.st_blocks &&
	      pread(fd, bytes, 3, 3 * CHUNK) == 3 && !memcmp(bytes, "far", 3),
	      "truncate the lower inode without disturbing a following inode");
	const char *truncate_safety = getenv("compressfs_test_indexed_safety");
	if (truncate_safety && !strcmp(truncate_safety, "2"))
		check(io_metric(root, "indexed_prepare_inode_walk_ns") == removal_walk,
		      "remove a single extent without a full inode walk");
	check(pwrite(other_fd, "left", 4, 2 * CHUNK) == 4 &&
	      pwrite(other_fd, "right", 5, 5 * CHUNK) == 5 && fsync(other_fd) == 0,
	      "write two sparse indexed extents in the lower inode");
	removal_walk = io_metric(root, "indexed_prepare_inode_walk_ns");
	check(ftruncate(other_fd, 0) == 0 && fstat(other_fd, &right) == 0 &&
	      !right.st_size && !right.st_blocks &&
	      pread(fd, bytes, 3, 3 * CHUNK) == 3 && !memcmp(bytes, "far", 3),
	      "remove both sparse extents without disturbing the following inode");
	if (truncate_safety && !strcmp(truncate_safety, "2"))
		check(io_metric(root, "indexed_prepare_inode_walk_ns") == removal_walk,
		      "remove a complete extent-leaf run without a full inode walk");
	check(ftruncate(other_fd, 6 * CHUNK) == 0 && fsync(other_fd) == 0,
	      "regrow the truncated file as a hole");
	close(root);
	check(ftruncate(fd, CHUNK + 2) == 0 && fstat(fd, &left) == 0 &&
	      left.st_size == CHUNK + 2 && left.st_blocks == 16,
	      "indexed truncate drops later extents");
	int tail_fd = open_file(path);
	unsigned char *tail = mmap(NULL, 4096, PROT_READ, MAP_SHARED, tail_fd, CHUNK);
	unsigned char resident = 0;

	check(tail != MAP_FAILED && close(tail_fd) == 0, "map the indexed EOF page read-only");
	check(tail[0] == 'l' &&
	      mincore(tail, 4096, &resident) == 0 && (resident & 1),
	      "cache the indexed partial EOF page before sparse growth");
	root = open_file(ROOT);
	uint64_t sparse_reads = io_metric(root, "read_windows");

	check(ftruncate(fd, 4 * CHUNK) == 0 &&
	      mincore(tail, 4096, &resident) == 0 && (resident & 1) &&
	      tail[1] == 'a' && tail[2] == 0 && tail[4095] == 0,
	      "sparse growth preserves the resident partial page and its zero tail");
	uint64_t before_shrink = io_metric(root, "read_windows");

	check(ftruncate(fd, 3 * CHUNK + 1) == 0 && fsync(fd) == 0 &&
	      io_metric(root, "read_windows") - before_shrink <= before_shrink - sparse_reads &&
	      fstat(fd, &left) == 0 && left.st_size == 3 * CHUNK + 1 && left.st_blocks == 16,
	      "shrinking a sparse tail avoids extra extent reads");
	check(mincore(tail, 4096, &resident) == 0 && (resident & 1) &&
	      tail[0] == 'l' && tail[2] == 0 && munmap(tail, 4096) == 0,
	      "indexed truncate preserves cached data before the new EOF");
	close(root);
	close(fd);
	close(other_fd);
	check(umount(ROOT) == 0, "unmount after indexed truncate");
	if (getenv("compressfs_fsck"))
		expect_fsck_status("-n", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "remount indexed truncate");
	other_fd = open_file(other_path);
	check(fstat(other_fd, &right) == 0 && right.st_size == 6 * CHUNK && !right.st_blocks &&
	      pread(other_fd, bytes, sizeof(bytes), 5 * CHUNK) == sizeof(bytes) &&
	      !memcmp(bytes, "\0\0\0\0\0\0\0\0", sizeof(bytes)) &&
	      lseek(other_fd, 0, SEEK_DATA) < 0 && errno == ENXIO,
	      "the regrown file stays sparse after remount");
	close(other_fd);
	fd = open_file(path);
	check(pread(fd, bytes, sizeof(bytes), CHUNK - 4) == sizeof(bytes) &&
	      !memcmp(bytes, "WWXXla\0\0", sizeof(bytes)) &&
	      lseek(fd, 3 * CHUNK, SEEK_DATA) < 0 && errno == ENXIO,
	      "indexed sparse growth cannot reveal truncated bytes after remount");
	root = open_file(ROOT);
	uint64_t tail_reads = io_metric(root, "read_windows");

	check(pread(fd, bytes, sizeof(bytes), 2 * CHUNK) == sizeof(bytes) &&
	      !memcmp(bytes, "\0\0\0\0\0\0\0\0", sizeof(bytes)) &&
	      io_metric(root, "read_windows") == tail_reads,
	      "verified sparse-tail read avoids the extent tree");
	struct fiemap empty_map = { .fm_start = 2 * CHUNK, .fm_length = CHUNK };

	check(lseek(fd, 2 * CHUNK, SEEK_DATA) < 0 && errno == ENXIO &&
	      lseek(fd, 2 * CHUNK, SEEK_HOLE) == 2 * CHUNK &&
	      lseek(fd, 3 * CHUNK + 1, SEEK_HOLE) < 0 && errno == ENXIO &&
	      ioctl(fd, FS_IOC_FIEMAP, &empty_map) == 0 && !empty_map.fm_mapped_extents &&
	      io_metric(root, "read_windows") == tail_reads,
	      "verified sparse-tail seeks and FIEMAP avoid the extent tree");
	close(root);
	close(fd);
	check(umount(ROOT) == 0, "unmount indexed truncate readback");
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount branched indexed volume for namespace creation");
	check(mkdir(ROOT "/created", 0750) == 0 &&
	      stat(ROOT, &right) == 0 && right.st_nlink == 3 &&
	      stat(ROOT "/created", &right) == 0 && right.st_ino == 252 &&
	      (right.st_mode & 0777) == 0750 && right.st_nlink == 2,
	      "indexed mkdir publishes a distinct inode and updates the parent");
	fd = open(ROOT "/created/sample", O_CREAT | O_EXCL | O_RDWR, 0640);
	check(fd >= 0 && fstat(fd, &left) == 0 && left.st_ino == 253 &&
	      (left.st_mode & 0777) == 0640 &&
	      write(fd, "created", 7) == 7 && fsync(fd) == 0,
	      "create and write an indexed regular file in the new directory");
	check(open(ROOT "/created/sample", O_CREAT | O_EXCL | O_RDWR, 0640) < 0 &&
	      errno == EEXIST, "indexed exclusive create refuses a duplicate name");
	check(rename(ROOT "/created/sample", ROOT "/moved") == 0 &&
	      access(ROOT "/created/sample", F_OK) < 0 && errno == ENOENT &&
	      stat(ROOT "/moved", &left) == 0 && left.st_ino == 253 &&
	      pread(fd, bytes, sizeof(bytes), 0) == 7 && !memcmp(bytes, "created", 7),
	      "indexed cross-directory rename preserves the open file and inode number");
	check(mkdir(ROOT "/created/swapdir", 0750) == 0 &&
	      syscall(SYS_renameat2, AT_FDCWD, ROOT "/moved", AT_FDCWD, ROOT "/created/swapdir",
		      RENAME_NOREPLACE) < 0 && errno == EEXIST,
	      "indexed rename with NOREPLACE refuses an existing entry");
	check(syscall(SYS_renameat2, AT_FDCWD, ROOT "/moved", AT_FDCWD, ROOT "/created/swapdir",
		      RENAME_EXCHANGE) == 0 &&
	      stat(ROOT "/moved", &left) == 0 && S_ISDIR(left.st_mode) && left.st_ino == 254 &&
	      stat(ROOT, &left) == 0 && left.st_nlink == 4 &&
	      stat(ROOT "/created", &left) == 0 && left.st_nlink == 2,
	      "indexed exchange updates links when a directory changes parent");
	close(fd);
	check(umount(ROOT) == 0, "unmount after indexed namespace creation");
	if (getenv("compressfs_fsck"))
		expect_fsck_status("-n", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "remount new indexed directory");
	fd = open_file(ROOT "/created/swapdir");
	check(fstat(fd, &left) == 0 && left.st_ino == 253 &&
	      pread(fd, bytes, sizeof(bytes), 0) == 7 && !memcmp(bytes, "created", 7),
	      "indexed creation, rename and exchange persist after remount");
	close(fd);
	check(umount(ROOT) == 0, "unmount indexed namespace creation readback");
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount indexed volume for removal");
	check(rmdir(ROOT "/created") < 0 && errno == ENOTEMPTY,
	      "indexed removal refuses a nonempty directory");
	fd = open(ROOT "/created/swapdir", O_RDWR);
	check(fd >= 0 && unlink(ROOT "/created/swapdir") == 0 &&
	      access(ROOT "/created/swapdir", F_OK) < 0 && errno == ENOENT &&
	      fstat(fd, &left) == 0 && left.st_nlink == 0 &&
	      rmdir(ROOT "/created") == 0 &&
	      access(ROOT "/created", F_OK) < 0 && errno == ENOENT,
	      "indexed unlink hides the name while an open file survives parent removal");
	check(pread(fd, bytes, sizeof(bytes), 0) == 7 && !memcmp(bytes, "created", 7) &&
	      pwrite(fd, "orphan", 6, 0) == 6 && fsync(fd) == 0,
	      "open indexed orphan remains readable and writable");
	check(statfs(ROOT, &space) == 0, "count indexed inodes before orphan eviction");
	uint64_t before_close = space.f_files;
	root = open_file(ROOT);
	check(fstat(fd, &left) == 0 && left.st_blocks > 0 &&
	      report_metric(root, STATS_XATTR, "inodes") == before_close &&
	      report_metric(root, STATS_XATTR, "orphan_inodes") == 1 &&
	      report_metric(root, STATS_XATTR, "orphan_allocated_bytes") ==
	      (uint64_t)left.st_blocks * 512,
	      "mounted accounting includes the open indexed orphan");
	verify_statfs_uuid(root);
	uint64_t orphan_bytes = (uint64_t)left.st_blocks * 512;

	if (getenv("compressfs_fsck"))
		record_volume_sample("/indexed-orphans.sqlite");
	close(fd);
	for (int attempt = 0; attempt < 100; attempt++) {
		check(statfs(ROOT, &space) == 0, "poll indexed orphan retirement");
		if (space.f_files < before_close)
			break;
		usleep(20000);
	}
	check(space.f_files + 1 == before_close, "indexed last close retires the orphan inode");
	check(report_metric(root, STATS_XATTR, "inodes") == before_close - 1 &&
	      report_metric(root, STATS_XATTR, "orphan_inodes") == 0 &&
	      report_metric(root, STATS_XATTR, "orphan_allocated_bytes") == 0,
	      "mounted accounting drops the retired indexed orphan");
	if (getenv("compressfs_fsck"))
		record_volume_sample("/indexed-orphans.sqlite");
	close(root);
	check(stat(ROOT "/moved", &right) == 0 && S_ISDIR(right.st_mode) &&
	      stat(ROOT, &right) == 0 && right.st_nlink == 3,
	      "indexed removal preserves the other directory and parent links");
	check(umount(ROOT) == 0, "unmount after indexed removal");
	if (getenv("compressfs_fsck")) {
		char *line = NULL;
		size_t capacity = 0;
		char expected[64];

		expect_fsck_status("-n", 0);
		export_stats("/indexed-orphans.sqlite", "/indexed-orphans.jsonl", false);
		FILE *history = fopen("/indexed-orphans.jsonl", "r");

		snprintf(expected, sizeof(expected), "\"orphan_allocated_bytes\":\"%llu\"",
			 (unsigned long long)orphan_bytes);
		check(history && getline(&line, &capacity, history) > 0 &&
		      strstr(line, "\"orphan_inodes\":\"1\"") && strstr(line, expected),
		      "SQLite history preserves the open orphan accounting");
		check(getline(&line, &capacity, history) > 0 &&
		      strstr(line, "\"orphan_inodes\":\"0\"") &&
		      strstr(line, "\"orphan_allocated_bytes\":\"0\""),
		      "SQLite history preserves the reclaimed orphan accounting");
		check(getline(&line, &capacity, history) < 0 && feof(history),
		      "exactly two orphan accounting samples");
		check(fclose(history) == 0, "close the orphan accounting history");
		export_stats("/indexed-orphans.sqlite", "/indexed-orphans-delta.jsonl", true);
		history = fopen("/indexed-orphans-delta.jsonl", "r");
		snprintf(expected, sizeof(expected), "\"orphan_allocated_bytes\":\"-%llu\"",
			 (unsigned long long)orphan_bytes);
		check(history && getline(&line, &capacity, history) > 0 &&
		      strstr(line, "\"space_delta\":{") && strstr(line, "\"orphan_inodes\":\"-1\"") &&
		      strstr(line, expected), "SQLite delta records released orphan allocations");
		free(line);
		fclose(history);
	}
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount indexed volume for replacement rename");
	fd = open(ROOT "/victim", O_CREAT | O_EXCL | O_RDWR, 0644);
	other_fd = open(ROOT "/candidate", O_CREAT | O_EXCL | O_RDWR, 0644);
	check(fd >= 0 && other_fd >= 0 && write(fd, "old", 3) == 3 &&
	      write(other_fd, "new", 3) == 3 && fstat(other_fd, &right) == 0 &&
	      rename(ROOT "/candidate", ROOT "/victim") == 0 &&
	      stat(ROOT "/victim", &left) == 0 && left.st_ino == right.st_ino,
	      "indexed rename publishes the replacement inode at the target name");
	check(fstat(fd, &left) == 0 && !left.st_nlink &&
	      pread(fd, bytes, sizeof(bytes), 0) == 3 && !memcmp(bytes, "old", 3) &&
	      pwrite(fd, "held", 4, 0) == 4 && fsync(fd) == 0,
	      "indexed rename preserves the replaced file through its open descriptor");
	close(fd);
	close(other_fd);
	check(mkdir(ROOT "/container", 0755) == 0 && mkdir(ROOT "/container/sub", 0755) == 0 &&
	      rename(ROOT "/moved", ROOT "/container") < 0 && errno == ENOTEMPTY &&
	      stat(ROOT "/container/sub", &right) == 0 &&
	      rename(ROOT "/container/sub", ROOT "/moved") == 0 &&
	      stat(ROOT "/moved", &left) == 0 && left.st_ino == right.st_ino &&
	      stat(ROOT "/container", &left) == 0 && left.st_nlink == 2 &&
	      stat(ROOT, &left) == 0 && left.st_nlink == 4,
	      "indexed directory replacement requires an empty target and balances both link counts");
	fd = open_file(ROOT "/victim");
	check(link(ROOT "/victim", ROOT "/container/alias") == 0 &&
	      fstat(fd, &left) == 0 && left.st_nlink == 2 &&
	      stat(ROOT "/container/alias", &right) == 0 && right.st_ino == left.st_ino &&
	      unlink(ROOT "/victim") == 0 && fstat(fd, &left) == 0 && left.st_nlink == 1,
	      "indexed hard links share an inode and unlink preserves the other name");
	close(fd);
	check(umount(ROOT) == 0, "unmount indexed replacement rename");
	if (getenv("compressfs_fsck"))
		expect_fsck_status("-n", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "remount after indexed replacement rename");
	fd = open_file(ROOT "/container/alias");
	check(pread(fd, bytes, sizeof(bytes), 0) == 3 && !memcmp(bytes, "new", 3) &&
	      access(ROOT "/candidate", F_OK) < 0 && errno == ENOENT &&
	      access(ROOT "/victim", F_OK) < 0 && errno == ENOENT,
	      "indexed replacement and its remaining hard link survive remount");
	close(fd);
	check(umount(ROOT) == 0, "unmount indexed replacement readback");
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount indexed namespace for a prefix insertion");
	char prefix[sizeof(ROOT "/") + 255];
	memcpy(prefix, ROOT "/", sizeof(ROOT "/") - 1);
	memset(prefix + sizeof(ROOT "/") - 1, '!', 255);
	prefix[sizeof(prefix) - 1] = '\0';
	root = open_file(ROOT);
	uint64_t prefix_writes = io_metric(root, "write_bytes");
	uint64_t prefix_packing = io_metric(root, "indexed_prepare_namespace_pack_ns");
	uint64_t prefix_walk = io_metric(root, "indexed_prepare_directory_walk_ns");
	uint64_t prefix_deltas = io_metric(root, "indexed_retained_delta_merges");
	fd = open(prefix, O_CREAT | O_EXCL | O_RDWR, 0600);
	check(fd >= 0 && close(fd) == 0 &&
	      io_metric(root, "write_bytes") - prefix_writes < 12 * 4096 &&
	      stat(path, &left) == 0 && left.st_ino == 251,
	      "prefix insertion keeps later indexed directory leaves in place");
	check(io_metric(root, "indexed_prepare_namespace_pack_ns") > prefix_packing &&
	      io_metric(root, "indexed_prepare_directory_walk_ns") > prefix_walk,
	      "account namespace packing and directory validation separately");
	const char *safety = getenv("compressfs_test_indexed_safety");
	if (safety && !strcmp(safety, "2"))
		check(io_metric(root, "indexed_inode_leaf_reuses") > 0 &&
		      io_metric(root, "indexed_directory_leaf_reuses") > 0 &&
		      io_metric(root, "indexed_retained_delta_merges") > prefix_deltas,
		      "prefix insertion reuses verified leaves and merges changed claims");
	check(stat(prefix, &right) == 0 &&
	      syscall(SYS_renameat2, AT_FDCWD, prefix, AT_FDCWD, path, RENAME_EXCHANGE) == 0 &&
	      stat(prefix, &left) == 0 && left.st_ino == 251 &&
	      stat(path, &left) == 0 && left.st_ino == right.st_ino &&
	      syscall(SYS_renameat2, AT_FDCWD, path, AT_FDCWD, prefix, RENAME_EXCHANGE) == 0,
	      "exchange names across indexed directory leaves in either key order");
	close(root);
	check(umount(ROOT) == 0 &&
	      mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0 &&
	      stat(prefix, &left) == 0 && stat(path, &left) == 0 && left.st_ino == 251,
	      "verify both ends of the indexed directory after the prefix insertion");
	check(umount(ROOT) == 0, "unmount indexed prefix insertion fixture");
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount indexed fixture for early inode retirement");
	root = open_file(ROOT);
	fd = open(other_path, O_RDWR);
	check(fd >= 0 && pwrite(fd, "x", 1, 0) == 1 &&
	      unlink(other_path) == 0 && report_metric(root, STATS_XATTR, "orphan_inodes") == 1,
	      "keep the early inode and its extent while its descriptor is open");
	uint64_t before_retire = io_metric(root, "indexed_inode_leaf_reuses");
	uint64_t directory_before_retire = io_metric(root, "indexed_directory_page_reads");
	check(close(fd) == 0, "close the unlinked early inode");
	for (int attempt = 0; attempt < 100 &&
	     report_metric(root, STATS_XATTR, "orphan_inodes"); attempt++)
		usleep(20000);
	check(report_metric(root, STATS_XATTR, "orphan_inodes") == 0 &&
	      stat(path, &left) == 0 && left.st_ino == 251 &&
	      io_metric(root, "indexed_directory_page_reads") == directory_before_retire,
	      "retire the early inode while preserving later inode identities");
	if (safety && !strcmp(safety, "2"))
		check(io_metric(root, "indexed_inode_leaf_reuses") > before_retire,
		      "reuse verified inode leaves even when retirement rebuilds extent claims");
	fd = open(path, O_RDWR);
	uint64_t clip_inode_walk = io_metric(root, "indexed_prepare_inode_walk_ns");
	uint64_t clip_delta_merges = io_metric(root, "indexed_retained_delta_merges");
	check(fd >= 0 && fstat(fd, &left) == 0 &&
	      ftruncate(fd, CHUNK + 1) == 0 && fstat(fd, &right) == 0 &&
	      right.st_size == CHUNK + 1 && right.st_blocks == left.st_blocks,
	      "clip the last extent without changing its allocation");
	if (safety && !strcmp(safety, "2"))
		check(io_metric(root, "indexed_prepare_inode_walk_ns") == clip_inode_walk &&
		      io_metric(root, "indexed_retained_delta_merges") == clip_delta_merges + 1,
		      "verify the clipped extent and its shared allocation from the delta");
	uint64_t growth_inode_walk = io_metric(root, "indexed_prepare_inode_walk_ns");
	check(ftruncate(fd, CHUNK + 3) == 0 && fsync(fd) == 0 &&
	      pread(fd, bytes, 3, CHUNK) == 3 && !memcmp(bytes, "l\0\0", 3) &&
	      close(fd) == 0,
	      "extending a clipped extent cannot reveal discarded bytes");
	if (safety && !strcmp(safety, "2"))
		check(io_metric(root, "indexed_prepare_inode_walk_ns") == growth_inode_walk,
		      "verify sparse growth from the changed inode path");
	close(root);
	check(umount(ROOT) == 0, "unmount indexed inode retirement fixture");
	if (getenv("compressfs_fsck"))
		expect_fsck_status("-n", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "remount after clipping and extending the last extent");
	fd = open_file(path);
	check(pread(fd, bytes, 3, CHUNK) == 3 && !memcmp(bytes, "l\0\0", 3) &&
	      close(fd) == 0 && umount(ROOT) == 0,
	      "the clipped tail remains zero after remount");
	verify_indexed_unaligned_batch();
	detach(loop);
	const char *const damaged_roots[] = {"indexed-bad-newest-root", "indexed-bad-older-root"};
	for (unsigned int i = 0; i < 2; i++) {
		loop = attach(damaged_roots[i], 1);
		check(mount(LOOP, ROOT, "compressfs", 0, NULL) < 0 &&
		      errno == EUCLEAN, "damaged indexed root refuses writable mount");
		check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
		      "mount the surviving indexed root after metadata damage");
		fd = open_file(path);
		root = open_file(ROOT);
		check(report_metric(root, STATS_XATTR, "checkpoint_roots") == 1 &&
		      report_metric(root, STATS_XATTR, "checkpoint_degraded") == 1 &&
		      report_metric(root, STATS_XATTR, "sequence") == 1 + i &&
		      fstat(fd, &left) == 0 && (left.st_mode & 0777) == (i ? 0600 : 0644) &&
		      pread(fd, bytes, sizeof(bytes), CHUNK - 4) == sizeof(bytes) &&
		      !memcmp(bytes, "WWWWlast", sizeof(bytes)),
		      "indexed recovery exposes the surviving generation and intact bytes");
		close(root);
		close(fd);
		check(umount(ROOT) == 0, "unmount indexed root recovery fixture");
		detach(loop);
	}
	puts("VM: branched indexed directory and compressed reads verified");
}

static void verify_paged(void)
{
	static const unsigned char expected_uuid[] = {
		0x1b, 0xfb, 0x04, 0x49, 0x88, 0x5b, 0x9a, 0xe2,
		0xce, 0x53, 0x0f, 0xa8, 0x7a, 0x30, 0x43, 0x26,
	};
	int loop = attach("paged", 1);
	unsigned char cross[16];
	struct stat st;
	struct statfs space;
	struct fsuuid2 uuid;

	check(mount(LOOP, ROOT, "compressfs", 0, NULL) == 0 && umount(ROOT) == 0,
	      "mount paged writable with default allocation verification");
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "pair_readahead") == 0, "mount paged image");
	list(ROOT, 1 | 2 | 16);
	int fd = open_file(ROOT "/sample");
	check(ioctl(fd, FS_IOC_GETFSUUID, &uuid) == 0 &&
	      uuid.len == sizeof(expected_uuid) && !memcmp(uuid.uuid, expected_uuid, sizeof(expected_uuid)),
	      "paged mount exposes the checkpoint UUID");
	check(fstat(fd, &st) == 0 && st.st_size == 84 * CHUNK + 7, "paged file size");
	check(st.st_blocks == 85 * (4096 / 512), "paged inode reports allocated payload blocks");
	check(fstatfs(fd, &space) == 0 && space.f_bfree == 38 && !space.f_bavail,
	      "paged statfs reports formatted free blocks on a read-only mount");
	int root = open_file(ROOT);
	check(report_metric(root, STATS_XATTR, "format") == 5 &&
	      report_metric(root, STATS_XATTR, "volume_uuid_hi") == UINT64_C(0x1bfb0449885b9ae2) &&
	      report_metric(root, STATS_XATTR, "logical_bytes") == 84 * CHUNK + 7 &&
	      report_metric(fd, STATS_XATTR, "allocated_bytes") == 85 * 4096 &&
	      report_metric(root, STATS_XATTR, "mount_id_lo") == io_metric(root, "mount_id_lo"),
	      "paged volume and file accounting expose known totals and identities");
	check(posix_fadvise(fd, 83 * CHUNK - 4096, 8192, POSIX_FADV_WILLNEED) == 0 &&
	      io_metric(root, "readahead_pairs") == 1,
	      "paged readahead pairs adjacent chunks across extent leaves");
	close(root);
	check(pread(fd, cross, sizeof(cross), 83 * CHUNK - 8) == sizeof(cross),
	      "read across paged extent leaves");
	for (size_t i = 0; i < sizeof(cross); i++)
		check(cross[i] == (i < 8 ? 'E' : 'F'), "paged compressed bytes");
	check(pread(fd, cross, sizeof(cross), 84 * CHUNK) == 7 &&
	      !memcmp(cross, "raw-end", 7), "paged raw tail and EOF");
	close(fd);
	check(umount(ROOT) == 0, "unmount paged image");
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "mount paged image read-only for compression attributes");
	fd = open_file(ROOT "/sample");
	verify_compression_attribute(fd, true);
	verify_extent_attribute(fd, 85);
	verify_paged_fiemap(fd);
	root = open_file(ROOT);
	unsigned long long verified_reads = io_metric(root, "read_windows");

	check(lseek(fd, 83 * CHUNK + 1, SEEK_DATA) == 83 * CHUNK + 1 &&
	      lseek(fd, 0, SEEK_HOLE) == 84 * CHUNK + 7 &&
	      io_metric(root, "read_windows") == verified_reads,
	      "verified dense paged seeks need no extent-tree reads");
	close(root);
	close(fd);
	check(umount(ROOT) == 0, "unmount verified read-only paged image");
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations,pair_readahead") == 0,
	      "mount paged image writable with paired readahead");
	fd = open(ROOT "/sample", O_RDWR);
	verify_compression_attribute(fd, true);
	root = open_file(ROOT);
	check(fd >= 0 && posix_fadvise(fd, CHUNK - 4096, 8192, POSIX_FADV_WILLNEED) == 0 &&
	      io_metric(root, "readahead_pairs") == 1,
	      "paged writable readahead submits a pair");
	unsigned long long simple = io_metric(root, "encode_simple_successes");

	check(pwrite(fd, "R", 1, CHUNK) == 1 && fsync(fd) == 0 &&
	      io_metric(root, "encode_simple_successes") == simple + 1 &&
	      pread(fd, cross, 2, CHUNK) == 2 && !memcmp(cross, "RB", 2),
	      "paged overwrite stores a literal patch and a run in a native frame");
	close(root);
	close(fd);
	check(umount(ROOT) == 0, "unmount paired paged writer");
	detach(loop);

	loop = attach("paged-empty", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0, "mount empty paged image");
	list(ROOT, 1 | 2);
	check(umount(ROOT) == 0, "unmount empty paged image");
	detach(loop);
	loop = attach("paged-empty", 1);
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount empty paged image for creation");
	check(statfs(ROOT, &space) == 0 && space.f_files == 2 && space.f_ffree == 1,
	      "empty paged volume reports one free inode slot");
	check(open(ROOT "/private", O_CREAT | O_EXCL | O_WRONLY, 0600) < 0 &&
	      errno == EOPNOTSUPP, "paged create refuses permissions it cannot store");
	fd = open(ROOT "/created", O_CREAT | O_EXCL | O_RDWR, 0644);
	check(fd >= 0 && fstat(fd, &st) == 0 && st.st_size == 0 &&
	      (st.st_mode & 0777) == 0644 && st.st_uid == 0 && st.st_gid == 0 &&
	      report_metric(fd, STATS_XATTR, "sequence") == 1,
	      "create and publish the empty paged file");
	check(fstatfs(fd, &space) == 0 && space.f_files == 2 && !space.f_ffree,
	      "paged file creation consumes the free inode slot");
	verify_compression_attribute(fd, false);
	verify_statfs_uuid(fd);
	verify_extent_attribute(fd, 0);
	check(open(ROOT "/second", O_CREAT | O_EXCL | O_WRONLY, 0644) < 0 &&
	      errno == ENOSPC, "paged create leaves the one-file capacity intact");
	check(write(fd, "created", 7) == 7 && fsync(fd) == 0,
	      "write the first extent of a newly created file");
	close(fd);
	check(umount(ROOT) == 0, "unmount created paged file");
	if (getenv("compressfs_fsck"))
		expect_fsck_status("-n", 0);
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "remount created paged file");
	fd = open_file(ROOT "/created");
	check(pread(fd, cross, 7, 0) == 7 && !memcmp(cross, "created", 7) &&
	      report_metric(fd, STATS_XATTR, "sequence") == 2, "read created file after remount");
	close(fd);
	check(umount(ROOT) == 0, "unmount created paged file readback");
	detach(loop);


	loop = attach("paged-no-allocation-summary", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "mount legacy paged image with verified allocations");
	fd = open_file(ROOT "/sample");
	check(fstat(fd, &st) == 0 && st.st_blocks == 85 * (4096 / 512),
	      "legacy paged file reports allocated blocks from the verified extent tree");
	close(fd);
	check(umount(ROOT) == 0, "unmount verified legacy paged image");
	detach(loop);

	const char *const sparse_images[] = { "paged-sparse", "paged-slot-one" };
	for (size_t i = 0; i < sizeof(sparse_images) / sizeof(sparse_images[0]); i++) {
		loop = attach(sparse_images[i], 0);
		check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0,
		      "mount sparse paged checkpoint from slot one");
		fd = open_file(ROOT "/sample");
		root = open_file(ROOT);
		check(report_metric(root, STATS_XATTR, "checkpoint_degraded") == (i != 0),
		      "paged accounting distinguishes a damaged alternate slot");
		close(root);
		check(fstat(fd, &st) == 0 && st.st_size == 86 * CHUNK &&
		      st.st_blocks == 85 * (4096 / 512) &&
		      report_metric(fd, STATS_XATTR, "sequence") == 1,
		      "newest paged checkpoint supplies sparse file size and allocation");
		check(fstatfs(fd, &space) == 0 && !space.f_bfree && !space.f_bavail,
		      "paged slot-one mount leaves free-space totals unavailable");
		check(pread(fd, cross, sizeof(cross), 84 * CHUNK) == sizeof(cross) &&
		      !memcmp(cross, "raw-end", 7) &&
		      !memcmp(cross + 7, (unsigned char[9]){0}, 9),
		      "paged pread zero-fills the invisible suffix");
		check(lseek(fd, 0, SEEK_HOLE) == 84 * CHUNK + 7 &&
		      lseek(fd, 83 * CHUNK - 1, SEEK_DATA) == 83 * CHUNK - 1 &&
		      lseek(fd, 85 * CHUNK, SEEK_HOLE) == 85 * CHUNK,
		      "paged sparse seek crosses leaves and recognizes clipped and absent chunks");
		check(lseek(fd, 84 * CHUNK + 7, SEEK_DATA) < 0 && errno == ENXIO &&
		      lseek(fd, 86 * CHUNK, SEEK_HOLE) < 0 && errno == ENXIO,
		      "paged sparse seek rejects absent data and EOF");
		void *mapping = mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, fd, 85 * CHUNK);

		check(mapping != MAP_FAILED && !memcmp(mapping, (unsigned char[4096]){0}, 4096),
		      "paged mmap zero-fills an unmapped chunk");
		check(munmap(mapping, 4096) == 0, "unmap paged sparse chunk");
		close(fd);
		check(umount(ROOT) == 0, "unmount sparse paged checkpoint");
		detach(loop);
	}
	puts("VM: paged checkpoint selection, damaged slot fallback, and sparse VFS reads verified");

	loop = attach("paged-orphan", 1);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "mount the newest checkpoint with an orphan inode");
	root = open_file(ROOT);
	check(report_metric(root, STATS_XATTR, "sequence") == 1 &&
	      access(ROOT "/sample", F_OK) < 0 && errno == ENOENT,
	      "a retained orphan is hidden from the mounted namespace");
	close(root);
	check(umount(ROOT) == 0, "unmount verified orphan checkpoint");
	if (getenv("compressfs_fsck"))
		expect_fsck_status("-n", 0);
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "writable mount recovers a persisted paged orphan");
	root = open_file(ROOT);
	check(report_metric(root, STATS_XATTR, "sequence") == 2 &&
	      report_metric(root, STATS_XATTR, "retained_only_bytes") > 0 &&
	      access(ROOT "/sample", F_OK) < 0 && errno == ENOENT,
	      "orphan retirement preserves the empty namespace and prior root allocations");
	close(root);
	check(umount(ROOT) == 0, "unmount retired orphan checkpoint");
	if (getenv("compressfs_fsck"))
		expect_fsck_status("-n", 0);
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "remount recovered orphan checkpoint");
	root = open_file(ROOT);
	check(report_metric(root, STATS_XATTR, "sequence") == 2,
	      "subsequent mounts do not retire the orphan twice");
	close(root);
	check(umount(ROOT) == 0, "unmount after checking orphan recovery idempotence");
	detach(loop);

	const off_t far = 20LL * 1024 * 1024 * 1024;
	loop = attach("paged-large-sparse", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0,
	      "mount formatter-generated 20 GiB sparse paged file");
	fd = open_file(ROOT "/sample");
	check(fstat(fd, &st) == 0 && st.st_size == far + 7 && st.st_blocks == 16,
	      "large sparse paged inode records two payload blocks");
	check(lseek(fd, 0, SEEK_HOLE) == CHUNK &&
	      lseek(fd, CHUNK, SEEK_DATA) == far &&
	      lseek(fd, far, SEEK_HOLE) == far + 7,
	      "sparse seek skips the large unmapped range");
	check(pread(fd, cross, sizeof(cross), far - 2) == 9 &&
	      !memcmp(cross, "\0\0far-end", 9), "pread crosses the last sparse boundary");
	close(fd);
	check(umount(ROOT) == 0, "unmount large sparse paged file");
	detach(loop);
	puts("VM: mounted formatter-generated 20 GiB sparse file in a 20 KiB paged image");

	loop = attach("paged-large-sparse", 1);
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount full paged image for overwrite");
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0 && pwrite(fd, "new-end", 7, far) < 0 && errno == ENOSPC &&
	      report_metric(fd, STATS_XATTR, "sequence") == 0 &&
	      pread(fd, cross, sizeof(cross), far) == 7 && !memcmp(cross, "far-end", 7),
	      "paged ENOSPC leaves the old checkpoint and data readable");
	close(fd);
	check(umount(ROOT) == 0, "unmount full paged image");
	detach(loop);

	const char *const overwritten_images[] = { "paged-overwritten", "paged-overwrite-fallback" };
	for (size_t i = 0; i < sizeof(overwritten_images) / sizeof(overwritten_images[0]); i++) {
		loop = attach(overwritten_images[i], 0);
		check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0,
		      "mount offline paged overwrite generation");
		fd = open_file(ROOT "/sample");
		check(report_metric(fd, STATS_XATTR, "sequence") == (i == 0) &&
		      pread(fd, cross, sizeof(cross), 84 * CHUNK) == 7 &&
		      !memcmp(cross, i == 0 ? "new-end" : "raw-end", 7),
		      "native reads select new bytes or recover the retained old bytes");
		check(pread(fd, cross, 1, 82 * CHUNK) == 1 && cross[0] == 'E',
		      "unchanged leaf remains readable after offline replacement");
		close(fd);
		check(umount(ROOT) == 0, "unmount offline paged overwrite generation");
		detach(loop);
	}
	puts("VM: native paged reads verified both retained offline overwrite generations");


	loop = attach("paged-overwritten", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "verify allocations across both retained paged roots");
	check(statfs(ROOT, &space) == 0 && space.f_bfree == 35 && !space.f_bavail,
	      "account for shared and private allocations in retained roots");
	root = open_file(ROOT);
	check(report_metric(root, STATS_XATTR, "free_data_bytes") == 35 * 4096 &&
	      report_metric(root, STATS_XATTR, "free_data_ranges") == 1 &&
	      report_metric(root, STATS_XATTR, "largest_free_data_range_bytes") == 35 * 4096,
	      "verified paged accounting reports the free tail");
	check(report_metric(root, STATS_XATTR, "mapped_bytes") == 84 * CHUNK + 7 &&
	      report_metric(root, STATS_XATTR, "raw_extents") == 1 &&
	      report_metric(root, STATS_XATTR, "zstd_extents") == 84 &&
	      report_metric(root, STATS_XATTR, "retained_only_bytes") == 4096 &&
	      report_metric(root, STATS_XATTR, "stored_bytes") < 85 * 4096,
	      "verified paged accounting reports compression and retained payloads");
	uint64_t retained_metadata = report_metric(root, STATS_XATTR, "retained_metadata_bytes");
	check(retained_metadata > 0 && report_metric(root, STATS_XATTR, "retained_payload_bytes") == 4096 &&
	      report_metric(root, STATS_XATTR, "filesystem_bytes") ==
	      report_metric(root, STATS_XATTR, "free_data_bytes") +
	      report_metric(root, STATS_XATTR, "allocated_bytes") +
	      report_metric(root, STATS_XATTR, "retained_payload_bytes") + retained_metadata +
	      report_metric(root, STATS_XATTR, "metadata_allocated_bytes") +
	      report_metric(root, STATS_XATTR, "checkpoint_slot_bytes"),
	      "paged accounting reconciles current and retained payload and metadata blocks");
	const char *const capacity_keys[] = {
		"filesystem_bytes", "allocated_bytes", "free_data_bytes", "retained_only_bytes",
		"metadata_allocated_bytes", "retained_metadata_bytes", "checkpoint_slot_bytes",
	};
	uint64_t mounted_capacity[sizeof(capacity_keys) / sizeof(capacity_keys[0])];
	if (getenv("compressfs_fsck")) {
		for (size_t i = 0; i < sizeof(mounted_capacity) / sizeof(mounted_capacity[0]); i++)
			mounted_capacity[i] = report_metric(root, STATS_XATTR, capacity_keys[i]);
		int status;
		pid_t child = fork();

		check(child >= 0, "fork paged stats collector");
		if (!child) {
			execl("/cfsstat", "cfsstat", "--record", "/paged.sqlite", ROOT, NULL);
			_exit(127);
		}
		check(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
		      WEXITSTATUS(status) == 0, "record paged accounting in SQLite");
	}
	close(root);
	check(umount(ROOT) == 0, "unmount verified paged allocation map");
	if (getenv("compressfs_fsck")) {
		char offline[2048];

		inspect_device("--paged", LOOP, NULL, offline, sizeof(offline));
		for (size_t i = 0; i < sizeof(mounted_capacity) / sizeof(mounted_capacity[0]); i++)
			check(metric_value(offline, capacity_keys[i]) == mounted_capacity[i],
			      "offline paged inspection matches mounted capacity accounting");
	}
	detach(loop);
	if (getenv("compressfs_fsck")) {
		char *line = NULL;
		size_t capacity = 0;

		export_stats("/paged.sqlite", "/paged.jsonl", false);
		FILE *history = fopen("/paged.jsonl", "r");

		check(history && getline(&line, &capacity, history) > 0 &&
		      strstr(line, "\"raw_extents\":\"1\"") &&
		      strstr(line, "\"zstd_extents\":\"84\"") &&
		      strstr(line, "\"retained_only_bytes\":\"4096\""),
		      "SQLite history preserves paged compression counters after unmount");
		char *io = strstr(line, "\"io\":{");
		char *sequence = strstr(line, "\"sequence\":\"1\"");

		check(io && sequence && sequence < io && strstr(io, "\"sequence\":\"1\""),
		      "exported I/O and allocation samples share the paged checkpoint");
		free(line);
		fclose(history);
	}

	const char *const recompressed[] = { "paged-recompressed", "paged-recompress-fallback" };
	unsigned char *expected = calloc(1, CHUNK + 5);

	check(expected != NULL, "allocate paged recompression readback");
	memset(expected, 'R', CHUNK - 14);
	for (size_t i = 0; i < sizeof(recompressed) / sizeof(recompressed[0]); i++) {
		loop = attach(recompressed[i], 0);
		check(mount(LOOP, ROOT, "compressfs", MS_RDONLY,
			    i == 0 ? "verify_allocations" : NULL) == 0,
		      "mount paged recompressed image or its retained raw generation");
		fd = open_file(ROOT "/sample");
		check(fstat(fd, &st) == 0 && st.st_size == CHUNK + 5 &&
		      st.st_blocks == (i == 0 ? 8 : CHUNK / 512) &&
		      report_metric(fd, STATS_XATTR, "sequence") == (i == 0),
		      "paged recompression reduces blocks and preserves size");
		for (size_t offset = 0; offset < CHUNK + 5; offset += 4096)
			check_window(fd, expected, CHUNK + 5, offset, 4096);
		close(fd);
		check(umount(ROOT) == 0, "unmount paged recompression fixture");
		if (getenv("compressfs_fsck"))
			expect_fsck_status("-n", i == 0 ? 0 : 4);
		detach(loop);
	}
	free(expected);
	puts("VM: native paged reads verify level-19 recompression and retained raw fallback");

	loop = attach("paged-cold-raw", 1);
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations,recompress=1") == 0,
	      "mount a paged volume with cold recompression enabled");
	fd = open_file(ROOT "/sample");
	root = open_file(ROOT);
	check(fstat(fd, &st) == 0 && st.st_blocks == CHUNK / 512,
	      "paged recompression starts with the raw allocation");
	for (int i = 0; i < 100 && !io_metric(root, "recompress_reclaims"); i++)
		usleep(100000);
	check(io_metric(root, "level10_commits") == 1 &&
	      io_metric(root, "recompress_reclaims") == 1 &&
	      report_metric(fd, STATS_XATTR, "sequence") == 2 &&
	      !report_metric(root, STATS_XATTR, "retained_only_bytes") &&
	      fstatfs(fd, &space) == 0 && space.f_bfree == 34 &&
	      report_metric(fd, STATS_XATTR, "zstd_extents") == 1 &&
	      fstat(fd, &st) == 0 && st.st_blocks == 8,
	      "cold paged recompression releases the raw allocation via checkpoint rotation");
	check(pread(fd, cross, sizeof(cross), CHUNK - 16) == sizeof(cross) &&
	      !memcmp(cross, "RR\0\0\0\0\0\0\0\0\0\0\0\0\0\0", sizeof(cross)),
	      "cold paged recompression preserves data and the hidden suffix");
	close(root);
	close(fd);
	check(umount(ROOT) == 0, "unmount after paged cold recompression");
	if (getenv("compressfs_fsck"))
		expect_fsck_status("-n", 0);
	detach(loop);
	puts("VM: paged cold recompression releases retained blocks under space pressure");
	verify_paged_hot_writes();
	verify_paged_level19();

	loop = attach("paged-reclaimed", 1);
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount the reclaimed paged image");
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0 && fstatfs(fd, &space) == 0 && space.f_bfree == 38 &&
	      report_metric(fd, STATS_XATTR, "sequence") == 2 &&
	      pread(fd, cross, 7, 84 * CHUNK) == 7 && !memcmp(cross, "new-end", 7),
	      "paged reclaim releases old blocks and preserves current file data");
	check(pwrite(fd, "reclaim", 7, 84 * CHUNK) == 7 && fsync(fd) == 0,
	      "write after offline paged reclaim");
	close(fd);
	check(umount(ROOT) == 0, "unmount reclaimed paged image");
	if (getenv("compressfs_fsck"))
		expect_fsck_status("-n", 0);
	detach(loop);

	loop = attach("paged-grown", 1);
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount the enlarged paged copy for writing");
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0 && fstatfs(fd, &space) == 0 && space.f_blocks == 256 &&
	      space.f_bfree == 163 && report_metric(fd, STATS_XATTR, "sequence") == 1 &&
	      pread(fd, cross, 7, 84 * CHUNK) == 7 && !memcmp(cross, "new-end", 7),
	      "enlarged paged mount preserves data and exposes added capacity");
	check(pwrite(fd, "grown!!", 7, 84 * CHUNK) == 7 && fsync(fd) == 0,
	      "publish a new checkpoint on the enlarged paged copy");
	close(fd);
	check(umount(ROOT) == 0, "unmount enlarged paged copy");
	if (getenv("compressfs_fsck"))
		expect_fsck_status("-n", 0);
	detach(loop);

	loop = attach("paged-grown-in-place", 1);
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount a paged image grown through its alternate checkpoint");
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0 && fstatfs(fd, &space) == 0 && space.f_blocks == 256 &&
	      report_metric(fd, STATS_XATTR, "sequence") == 2 &&
	      pread(fd, cross, 7, 84 * CHUNK) == 7 && !memcmp(cross, "new-end", 7),
	      "paged growth mounts with mixed retained capacities");
	check(pwrite(fd, "grown!!", 7, 84 * CHUNK) == 7 && fsync(fd) == 0,
	      "write after in-place paged growth");
	close(fd);
	check(umount(ROOT) == 0, "unmount paged growth fixture");
	if (getenv("compressfs_fsck"))
		expect_fsck_status("-n", 0);
	detach(loop);

	loop = attach("paged-overwritten", 1);
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount paged image for verified synchronous overwrites");
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0 && pread(fd, cross, sizeof(cross), 84 * CHUNK) == 7 &&
	      !memcmp(cross, "new-end", 7), "prime paged cache before writing");
	check(pwrite(fd, "iv", 2, 84 * CHUNK + 1) == 2 && fsync(fd) == 0,
	      "durably patch a paged raw tail through VFS");
	check(pread(fd, cross, sizeof(cross), 84 * CHUNK) == 7 &&
	      !memcmp(cross, "niv-end", 7), "paged cache reflects the published bytes");
	unsigned char *chunk = malloc(CHUNK);
	check(chunk != NULL, "allocate paged test chunk");
	memset(chunk, 'Z', CHUNK);
	memset(chunk + CHUNK / 4, 'Y', CHUNK / 4);
	root = open_file(ROOT);
	uint64_t path_reads = io_metric(root, "read_windows");
	uint64_t write_windows = io_metric(root, "write_windows");

	check(pwrite(fd, chunk, CHUNK, 0) == CHUNK && fsync(fd) == 0,
	      "durably overwrite a paged chunk with compressible bytes");
	check(io_metric(root, "read_windows") - path_reads == 2,
	      "paged overwrite reads its leaf and parent once each");
	check(io_metric(root, "write_windows") - write_windows == 2,
	      "paged overwrite batches payload and metadata before a separate slot write");
	check(io_metric(root, "encode_workspace_allocs") == 0 &&
	      io_metric(root, "encode_simple_successes") == 1 &&
	      io_metric(root, "encode_simple_ns") == io_metric(root, "encode_ns"),
	      "overwrite with three long runs encodes without codec scratch");
	check(pread(fd, cross, 2, CHUNK / 4 - 1) == 2 && !memcmp(cross, "ZY", 2),
	      "read across the boundary between encoded runs");
	close(root);
	/* Alternating bytes are compressible by Zstd matches but cannot fit
	 * into one allocation block as literals.
	 */
	for (size_t i = 0; i < 8192; i++)
		chunk[i] = i % 2 ? 'A' : 'Q';
	memcpy(chunk + 8192 - 4, "ZXYZ", 4);
	check(pwrite(fd, chunk, 8192, CHUNK - 8192) == 8192 && fsync(fd) == 0,
	      "patch a paged compressed chunk with alternating bytes");
	free(chunk);
	root = open_file(ROOT);
	check(io_metric(root, "encode_attempts") == 2 &&
	      io_metric(root, "encode_simple_successes") == 1 &&
	      io_metric(root, "encode_workspace_allocs") == 1 &&
	      io_metric(root, "encode_workspace_bytes") > 0,
	      "nonuniform patch uses the fallback encoder and one-block inputs skip encoding");
	check(report_metric(fd, STATS_XATTR, "raw_extents") == 1 &&
	      report_metric(fd, STATS_XATTR, "zstd_extents") == 84 &&
	      report_metric(fd, STATS_XATTR, "mapped_bytes") == 84 * CHUNK + 7,
	      "paged compression totals follow copy-on-write updates");
	close(root);
	check(pwrite(fd, "go", 2, 84 * CHUNK + 10) == 2 && fsync(fd) == 0 &&
	      fstat(fd, &st) == 0 && st.st_size == 84 * CHUNK + 12 &&
	      pread(fd, cross, sizeof(cross), 84 * CHUNK) == 12 &&
	      !memcmp(cross, "niv-end\0\0\0go", 12),
	      "extend the paged tail and zero-fill the gap");
	check(pwrite(fd, "far", 3, 86 * CHUNK + 5) == 3 && fsync(fd) == 0 &&
	      lseek(fd, 85 * CHUNK, SEEK_DATA) == 86 * CHUNK,
	      "insert a paged chunk beyond an unmapped gap");
	close(fd);
	check(umount(ROOT) == 0, "unmount paged writer");
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "remount after native paged overwrites");
	fd = open_file(ROOT "/sample");
	check(report_metric(fd, STATS_XATTR, "sequence") == 6 &&
	      pread(fd, cross, 1, 0) == 1 && cross[0] == 'Z' &&
	      pread(fd, cross, 5, CHUNK - 4) == 5 && !memcmp(cross, "ZXYZB", 5) &&
	      fstat(fd, &st) == 0 && st.st_size == 86 * CHUNK + 8 &&
	      pread(fd, cross, 12, 84 * CHUNK) == 12 &&
	      !memcmp(cross, "niv-end\0\0\0go", 12) &&
	      pread(fd, cross, sizeof(cross), 86 * CHUNK - 2) == 10 &&
	      !memcmp(cross, "\0\0\0\0\0\0\0far", 10), "paged writes and growth survive remount");
	close(fd);
	check(umount(ROOT) == 0, "unmount paged overwrite readback");
	if (getenv("compressfs_fsck"))
		expect_fsck_status("-n", 0);
	detach(loop);
	puts("VM: native paged overwrite and durable remount verified");

	loop = attach("paged-empty-file", 1);
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount paged image with an empty extent tree");
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0 && pwrite(fd, "first", 5, CHUNK) == 5 && fsync(fd) == 0 &&
	      lseek(fd, 0, SEEK_DATA) == CHUNK,
	      "create the first paged extent");
	check(pwrite(fd, "left", 4, 0) == 4 && fsync(fd) == 0 &&
	      pread(fd, cross, 4, 0) == 4 && !memcmp(cross, "left", 4) &&
	      pread(fd, cross, 5, CHUNK) == 5 && !memcmp(cross, "first", 5),
	      "insert before the first paged extent");
	struct stat before_rename, after_rename;
	check(fstat(fd, &before_rename) == 0 &&
	      rename(ROOT "/sample", ROOT "/renamed") == 0 &&
	      access(ROOT "/sample", F_OK) < 0 && errno == ENOENT &&
	      stat(ROOT "/renamed", &after_rename) == 0 &&
	      before_rename.st_ino == after_rename.st_ino &&
	      pread(fd, cross, 5, CHUNK) == 5 && !memcmp(cross, "first", 5),
	      "paged rename keeps the inode and open descriptor");
	root = open_file(ROOT);
	check(fsync(root) == 0, "sync paged directory after rename");
	close(root);
	close(fd);
	check(umount(ROOT) == 0, "unmount paged tree initialized by writes");
	if (getenv("compressfs_fsck"))
		expect_fsck_status("-n", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "remount after paged rename");
	fd = open_file(ROOT "/renamed");
	check(report_metric(fd, STATS_XATTR, "sequence") == 3 &&
	      fstat(fd, &after_rename) == 0 && before_rename.st_ino == after_rename.st_ino &&
	      pread(fd, cross, 4, 0) == 4 && !memcmp(cross, "left", 4),
	      "paged rename and contents persist after remount");
	close(fd);
	if (getenv("compressfs_fsck"))
		expect_device_maintenance_format(LOOP, "remove", "--paged", "renamed", 1);
	check(umount(ROOT) == 0, "unmount paged rename readback");
	if (getenv("compressfs_fsck")) {
		expect_device_maintenance_format(LOOP, "remove", "--paged", "renamed", 0);
		expect_fsck_status("-n", 0);
		check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations") == 0,
		      "mount paged volume after offline removal");
		root = open_file(ROOT);
		check(access(ROOT "/renamed", F_OK) < 0 && errno == ENOENT &&
		      report_metric(root, STATS_XATTR, "retained_only_bytes") > 0,
		      "removed file is absent while its payload remains recoverable");
		fd = open(ROOT "/replacement", O_CREAT | O_EXCL | O_RDWR, 0644);
		check(fd >= 0 && fstat(fd, &st) == 0 && st.st_size == 0 && fsync(fd) == 0,
		      "create an empty replacement inode after offline removal");
		check(pwrite(fd, "open", 4, 0) == 4 && unlink(ROOT "/replacement") == 0 &&
		      fstat(fd, &st) == 0 && st.st_nlink == 0 &&
		      access(ROOT "/replacement", F_OK) < 0 && errno == ENOENT,
		      "unlink removes the paged name while the inode remains open");
		check(open(ROOT "/next", O_CREAT | O_EXCL | O_RDWR, 0644) < 0 && errno == ENOSPC,
		      "paged create cannot reuse the key of an open orphan");
		check(pread(fd, cross, 4, 0) == 4 && !memcmp(cross, "open", 4) &&
		      pwrite(fd, "orphan", 6, 0) == 6 && fsync(fd) == 0 &&
		      pread(fd, cross, 6, 0) == 6 && !memcmp(cross, "orphan", 6),
		      "open paged orphan supports durable reads and writes");
		close(fd);
		for (int attempt = 0; attempt < 100; attempt++) {
			fd = open(ROOT "/next", O_CREAT | O_EXCL | O_RDWR, 0644);
			if (fd >= 0)
				break;
			check(errno == ENOSPC, "wait only for paged orphan retirement");
			usleep(20000);
		}
		check(fd >= 0 && fstat(fd, &st) == 0 && st.st_size == 0,
		      "final close allows the paged inode key to be reused");
		close(fd);
		close(root);
		check(umount(ROOT) == 0, "unmount paged volume with replacement inode");
		expect_fsck_status("-n", 0);
	}
	detach(loop);

	loop = attach("paged-full-leaf", 1);
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount paged image with a full single-leaf root");
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0 && pwrite(fd, "split", 5, 83 * CHUNK) == 5 && fsync(fd) == 0,
	      "split a full paged leaf and publish a branch root");
	close(fd);
	check(umount(ROOT) == 0, "unmount paged split tree");
	if (getenv("compressfs_fsck"))
		expect_fsck_status("-n", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "remount paged split tree");
	fd = open_file(ROOT "/sample");
	check(pread(fd, cross, 5, 83 * CHUNK) == 5 && !memcmp(cross, "split", 5) &&
	      pread(fd, cross, 1, 0) == 1 && cross[0] == 'A' &&
	      pread(fd, cross, 1, 82 * CHUNK) == 1 && cross[0] == 'E',
	      "both split leaves remain readable after remount");
	close(fd);
	check(umount(ROOT) == 0, "unmount paged split readback");
	detach(loop);

	loop = attach("paged-full-leaf", 1);
	check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount split tree for paged truncate");
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0, "open paged file for truncate");
	volatile unsigned char *private = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
					      MAP_PRIVATE, fd, 83 * CHUNK);
	check(private != MAP_FAILED && private[0] == 's', "map the paged suffix");
	private[0] = 'x';
	root = open_file(ROOT);
	write_windows = io_metric(root, "write_windows");
	check(fd >= 0 && pread(fd, cross, 5, 83 * CHUNK) == 5 &&
	      ftruncate(fd, 42 * CHUNK + 3) == 0 && fsync(fd) == 0 &&
	      fstat(fd, &st) == 0 && st.st_blocks == 43 * 8 &&
	      pread(fd, cross, sizeof(cross), 42 * CHUNK) == 3 &&
	      !memcmp(cross, "QQQ", 3), "truncate prunes suffix leaves and clips the boundary");
	check(io_metric(root, "write_windows") - write_windows == 2,
	      "paged truncate batches replacement pages before a separate slot write");
	close(root);
	check(report_metric(fd, STATS_XATTR, "mapped_bytes") == 42 * CHUNK + 3 &&
	      report_metric(fd, STATS_XATTR, "zstd_extents") == 43 &&
	      !report_metric(fd, STATS_XATTR, "raw_extents"),
	      "paged compression accounting uses the clipped visible length");
	pid_t probe = fork();
	int probe_status;
	check(probe >= 0, "fork paged private-mapping probe");
	if (!probe)
		_exit(private[0]);
	check(waitpid(probe, &probe_status, 0) == probe && WIFSIGNALED(probe_status) &&
	      WTERMSIG(probe_status) == SIGBUS, "paged truncate revokes private pages past EOF");
	check(munmap((void *)private, 4096) == 0, "unmap private paged view");
	root = open_file(ROOT);
	uint64_t reads = io_metric(root, "read_windows");

	check(ftruncate(fd, 84 * CHUNK) == 0 && fsync(fd) == 0 &&
	      io_metric(root, "read_windows") == reads,
	      "paged sparse growth reuses current claims without reading tree pages");
	close(root);
	check(pread(fd, cross, sizeof(cross), 42 * CHUNK) == sizeof(cross) &&
	      !memcmp(cross, "QQQ\0\0\0\0\0\0\0\0\0\0\0\0\0", sizeof(cross)) &&
	      pread(fd, cross, 2, 83 * CHUNK) == 2 && !cross[0] && !cross[1],
	      "growing a truncated paged file does not expose old bytes");
	close(fd);
	check(umount(ROOT) == 0, "unmount paged truncation");
	if (getenv("compressfs_fsck"))
		expect_fsck_status("-n", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "remount paged truncation");
	fd = open_file(ROOT "/sample");
	check(fstat(fd, &st) == 0 && st.st_size == 84 * CHUNK &&
	      lseek(fd, 42 * CHUNK, SEEK_HOLE) == 42 * CHUNK + 3 &&
	      pread(fd, cross, 2, 83 * CHUNK) == 2 && !cross[0] && !cross[1],
	      "paged truncate and sparse growth persist across remount");
	close(fd);
	check(umount(ROOT) == 0, "unmount paged truncate readback");
	detach(loop);
	puts("VM: paged truncate prunes, clips, grows sparsely, and persists");

	loop = attach("paged-overlapping-payloads", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations") < 0 &&
	      errno == EUCLEAN, "reject overlapping payload ownership on verified mount");
	detach(loop);
	puts("VM: paged allocation verification counts shared space and rejects overlaps");

	loop = attach("paged-bad-older-root", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0,
	      "paged mount keeps the valid newest root when the older root is damaged");
	root = open_file(ROOT);
	check(report_metric(root, STATS_XATTR, "checkpoint_degraded") == 1 &&
	      report_metric(root, STATS_XATTR, "sequence") == 1,
	      "paged accounting reports a damaged older root without falling back");
	close(root);
	check(umount(ROOT) == 0, "unmount paged image with damaged older root");
	detach(loop);

	bool check_paged_repair = getenv("compressfs_fsck") != NULL;

	loop = attach("paged-bad-root", check_paged_repair);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0,
	      "paged mount falls back from invalid newest root page");
	fd = open_file(ROOT "/sample");
	root = open_file(ROOT);
	check(report_metric(root, STATS_XATTR, "checkpoint_degraded") == 1,
	      "paged accounting reports fallback from a damaged root");
	close(root);
	check(fstat(fd, &st) == 0 && st.st_size == 84 * CHUNK + 7 &&
	      report_metric(fd, STATS_XATTR, "sequence") == 0,
	      "paged fallback reports the surviving older generation");
	check(pread(fd, cross, sizeof(cross), 84 * CHUNK) == 7 &&
	      !memcmp(cross, "raw-end", 7), "read payload through the surviving paged root");
	close(fd);
	if (check_paged_repair)
		expect_fsck_status("--repair-in-place", 8);
	check(umount(ROOT) == 0, "unmount paged fallback");
	if (check_paged_repair) {
		expect_fsck_status("--repair-in-place", 1);
		expect_fsck_status("-n", 0);
		check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations") == 0,
		      "mount repaired paged device writable");
		fd = open_file(ROOT "/sample");
		check(report_metric(fd, STATS_XATTR, "sequence") == 1 &&
		      pread(fd, cross, sizeof(cross), 84 * CHUNK) == 7 &&
		      !memcmp(cross, "raw-end", 7), "read restored paged checkpoint after in-place repair");
		close(fd);
		check(umount(ROOT) == 0, "unmount repaired paged device");
		puts("VM: paged in-place repair verified on a disposable block device");
	}
	detach(loop);
	loop = attach("paged-no-root", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) < 0 && errno == EUCLEAN,
	      "reject paged image with no valid root");
	detach(loop);

	const char *const invalid_geometry[] = {
		"paged-inode-less-root", "paged-root-with-zero-allocation",
		"paged-allocation-without-root", "paged-allocation-without-metadata-space",
		"paged-leaf-past-eof", "paged-leaf-bad-allocation-total",
	};
	for (size_t i = 0; i < sizeof(invalid_geometry) / sizeof(invalid_geometry[0]); i++) {
		loop = attach(invalid_geometry[i], 0);
		check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) < 0 && errno == EUCLEAN,
		      invalid_geometry[i]);
		if (getenv("compressfs_fsck"))
			expect_fsck_status("-n", 4);
		detach(loop);
	}

	loop = attach("paged-bad-payload", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0, "mount paged image with damaged payload");
	fd = open_file(ROOT "/sample");
	check(pread(fd, cross, 1, 0) < 0 && errno == EIO, "paged payload CRC failure");
	root = open_file(ROOT);
	check(!io_metric(root, "read_iter_bytes"), "failed CRC read returns no accounted user bytes");
	close(root);
	close(fd);
	check(umount(ROOT) == 0, "unmount damaged paged image");
	if (check_paged_repair) {
		expect_offline_check(LOOP, "--salvage-copy", "/fixtures/paged-salvaged", 1);
		expect_fsck_status("-n", 4);
	}
	detach(loop);
	if (check_paged_repair) {
		loop = attach("paged-salvaged", 1);
		expect_fsck_status("-n", 0);
		check(mount(LOOP, ROOT, "compressfs", 0, "verify_allocations") == 0,
		      "mount salvaged paged device writable");
		fd = open_file(ROOT "/sample");
		check(fstat(fd, &st) == 0 && st.st_size == 84 * CHUNK + 7 &&
		      lseek(fd, 0, SEEK_HOLE) == 0 &&
		      pread(fd, cross, 1, 0) == 1 && !cross[0] &&
		      pread(fd, cross, sizeof(cross), 84 * CHUNK) == 7 &&
		      !memcmp(cross, "raw-end", 7), "paged salvage preserves intact data and exposes a hole");
		close(fd);
		check(umount(ROOT) == 0, "unmount salvaged paged device");
		detach(loop);
		puts("VM: paged salvage restored readable data to a writable copy");
	}
	puts("VM: native paged mounts, directory entries, transparent reads, and CRC errors verified");
}

static void verify_upgraded_image(void)
{
	int loop = attach("v4-upgraded", 1);
	struct space_stats stats;
	int fd;

	check(mount(LOOP, ROOT, "compressfs", 0, NULL) == 0, "mount migrated v4 namespace");
	fd = open(ROOT "/outer/shared", O_RDWR);
	check(fd >= 0, "open migrated nested file");
	check_window(fd, (const unsigned char *)"offline child", 13, 0, 13);
	stats = space_stats(fd);
	check(stats.format == 4 && stats.sequence == 3, "migration preserves generation");
	check(pwrite(fd, "v4", 2, 0) == 2 && fsync(fd) == 0, "write migrated v4 file");
	check_window(fd, (const unsigned char *)"v4fline child", 13, 0, 13);
	close(fd);
	check(umount(ROOT) == 0, "unmount migrated image");
	detach(loop);
	puts("VM: v3-to-v4 migration preserves and updates nested file data");
}

static void verify_large_extent_table(void)
{
	int loop = attach("v4-wide", 1);
	const off_t last = (off_t)4096 * CHUNK;
	struct space_stats stats;
	struct statfs space;
	unsigned char byte;
	int fd, root;
	unsigned long long first_write, before, delta, prepare, publish, count;

	check(mount(LOOP, ROOT, "compressfs", 0, "recompress=60") == 0, "mount v4 image");
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0 && fstatfs(fd, &space) == 0 && space.f_bavail == 2,
	      "v4 data geometry excludes large metadata banks");
	stats = space_stats(fd);
	check(stats.format == 4 && stats.raw == 4097 && stats.logical == (uint64_t)last + 1,
	      "report an extent table beyond the v3 limit");
	check(pread(fd, &byte, 1, last) == 1 && byte == 4096 % 251,
	      "read extent beyond the v3 limit");
	root = open_file(ROOT);
	before = io_metric(root, "write_bytes");
	check(pwrite(fd, "N", 1, last + CHUNK) == 1 && fsync(fd) == 0,
	      "commit another v4 extent");
	check(io_metric(root, "write_bytes") - before > 128 * 1024,
	      "first v4 publication writes unknown bank");
	check(io_metric(root, "file_prepare_calls") == 1 &&
	      io_metric(root, "checkpoint_io_calls") == 1, "account for the wide v4 append");
	printf("VM: v4 4098-extent append preparation %llu ns, checkpoint I/O %llu ns\n",
	       io_metric(root, "file_prepare_ns"), io_metric(root, "checkpoint_io_ns"));
	before = io_metric(root, "write_bytes");
	check(fchmod(fd, 0600) == 0, "write a full metadata snapshot into a short bank");
	first_write = io_metric(root, "write_bytes") - before;
	check(first_write > 128 * 1024, "measure full metadata publication");
	for (int i = 1; i < 3; i++)
		check(fchmod(fd, 0600 | i) == 0, "rotate v4 metadata banks");
	before = io_metric(root, "write_bytes");
	check(fchmod(fd, 0640) == 0, "publish sparse v4 metadata change");
	delta = io_metric(root, "write_bytes") - before;
	printf("VM: v4 full-bank publication wrote %llu bytes, dirty-block publication %llu bytes\n",
	       first_write, delta);
	check(delta <= 3 * 4096 && delta >= 2 * 4096,
	      "v4 writes only changed and trailing metadata blocks plus checkpoint");
	prepare = io_metric(root, "file_prepare_ns");
	publish = io_metric(root, "checkpoint_io_ns");
	count = io_metric(root, "checkpoint_io_calls");
	check(pwrite(fd, "W", 1, last + CHUNK) == 1 && fsync(fd) == 0,
	      "overwrite on a rotated v4 metadata bank");
	check(io_metric(root, "file_prepare_calls") == 2 &&
	      io_metric(root, "checkpoint_io_calls") == count + 1 &&
	      io_metric(root, "file_prepare_ns") > prepare &&
	      io_metric(root, "checkpoint_io_ns") > publish, "account for the wide v4 overwrite");
	printf("VM: v4 4098-extent overwrite preparation %llu ns, checkpoint I/O %llu ns\n",
	       io_metric(root, "file_prepare_ns") - prepare,
	       io_metric(root, "checkpoint_io_ns") - publish);
	close(root);
	close(fd);
	check(umount(ROOT) == 0, "unmount v4");
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0, "reopen v4 image");
	fd = open_file(ROOT "/sample");
	stats = space_stats(fd);
	check(stats.sequence == 7 && stats.raw == 4098 &&
	      pread(fd, &byte, 1, last + CHUNK) == 1 && byte == 'W',
	      "read newly committed extent after v4 remount");
	close(fd);
	check(umount(ROOT) == 0, "unmount reopened v4");
	detach(loop);
	puts("VM: v4 validates, writes and reopens a table beyond 4096 extents");
}

static void verify_punch_hole(void)
{
	int loop = attach("v3-punch", 1);
	unsigned char *payload = malloc(3 * CHUNK);
	struct stat st;
	struct statfs space;
	int fd, root;
	const int mode = FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE;

	check(payload != NULL, "allocate hole-punch test input");
	memset(payload, 'A', 3 * CHUNK);
	check(mount(LOOP, ROOT, "compressfs", 0, "writeback") == 0,
	      "mount image for hole punch");
	root = open_file(ROOT);
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0 && write(fd, payload, 3 * CHUNK) == 3 * CHUNK,
	      "stage three chunks for hole punch");
	check_window(fd, payload, 3 * CHUNK, CHUNK, 4096);
	check(fallocate(fd, mode, CHUNK + 1, CHUNK) < 0 && errno == ENOSPC,
	      "edge replacement fails atomically without free blocks");
	check_window(fd, payload, 3 * CHUNK, CHUNK - 16, 32);
	check_window(fd, payload, 3 * CHUNK, 2 * CHUNK - 16, 32);
	check(posix_fadvise(fd, 0, 0, POSIX_FADV_DONTNEED) == 0 &&
	      posix_fadvise(fd, 0, 0, POSIX_FADV_SEQUENTIAL) == 0,
	      "prepare cold sequential reads before punching");
	for (size_t offset = 0; offset < 3 * CHUNK; offset += 8192)
		check_window(fd, payload, 3 * CHUNK, offset, 8192);
	printf("VM: %llu large read folios filled before hole punch\n",
	       io_metric(root, "large_read_folios"));
	unsigned long long windows = io_metric(root, "read_windows");

	check(fallocate(fd, mode, CHUNK, CHUNK) == 0, "punch a complete chunk on a full device");
	check(io_metric(root, "read_windows") == windows,
	      "whole-chunk punch avoids reading the discarded payload");
	memset(payload + CHUNK, 0, CHUNK);
	check_window(fd, payload, 3 * CHUNK, CHUNK - 16, 32);
	check_window(fd, payload, 3 * CHUNK, 2 * CHUNK - 16, 32);
	check(lseek(fd, 0, SEEK_HOLE) == CHUNK &&
	      lseek(fd, CHUNK, SEEK_DATA) == 2 * CHUNK, "find punched logical hole");
	check(fstat(fd, &st) == 0 && st.st_size == 3 * CHUNK &&
	      st.st_blocks == 2 * CHUNK / 512, "punch keeps size and drops allocation");
	check(fstatfs(fd, &space) == 0 && !space.f_bavail,
	      "older checkpoint still pins punched blocks");
	check(report_metric(root, STATS_XATTR, "retained_only_bytes") == CHUNK &&
	      !report_metric(root, STATS_XATTR, "free_data_bytes") &&
	      !report_metric(root, STATS_XATTR, "pending_reserved_bytes"),
	      "account for punched allocation pinned by recovery checkpoint");
	check(fchmod(fd, 0600) == 0 && fstatfs(fd, &space) == 0 &&
	      space.f_bavail == CHUNK / 4096, "checkpoint rotation releases punched blocks");
	check(!report_metric(root, STATS_XATTR, "retained_only_bytes") &&
	      report_metric(root, STATS_XATTR, "free_data_bytes") == CHUNK,
	      "rotation moves retained allocation into free space");
	close(root);
	close(fd);
	check(umount(ROOT) == 0, "unmount punched image");
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0, "remount punched image");
	fd = open_file(ROOT "/sample");
	check_window(fd, payload, 3 * CHUNK, CHUNK - 16, 32);
	check_window(fd, payload, 3 * CHUNK, 2 * CHUNK - 16, 32);
	close(fd);
	check(umount(ROOT) == 0, "unmount reopened punched image");
	detach(loop);
	free(payload);
	puts("VM: aligned hole punch preserves size and neighboring data across remount");
}

static void verify_unaligned_punch(void)
{
	int loop = attach("v3-punch-edges", 1);
	unsigned char *payload = malloc(3 * CHUNK);
	const int mode = FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE;
	const off_t start = CHUNK - 23;
	const off_t end = 2 * CHUNK + 17;
	struct stat st;
	int fd, neighbor;

	check(payload != NULL, "allocate unaligned punch fixture");
	memset(payload, 'P', 3 * CHUNK);
	check(mount(LOOP, ROOT, "compressfs", 0, NULL) == 0, "mount unaligned punch image");
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0 && space_stats(fd).zstd == 1, "open seeded compressed edge");
	check_window(fd, payload, 3 * CHUNK, end - 25, 50);
	check(fallocate(fd, mode, start, end - start) == 0, "punch across partial edges");
	memset(payload + start, 0, end - start);
	check(fallocate(fd, mode, end + 6, 19) == 0, "punch interior of one chunk");
	memset(payload + end + 6, 0, 19);
	check(fallocate(fd, mode, 3 * CHUNK - 13, CHUNK) == 0,
	      "punch spanning the end of file");
	memset(payload + 3 * CHUNK - 13, 0, 13);
	check(fstat(fd, &st) == 0 && st.st_size == 3 * CHUNK, "partial punch keeps size");
	check(lseek(fd, 0, SEEK_HOLE) == start &&
	      lseek(fd, start, SEEK_DATA) == 2 * CHUNK, "partial punch reports representable holes");
	for (size_t offset = 0; offset < 3 * CHUNK; offset += 4096)
		check_window(fd, payload, 3 * CHUNK, offset, 4096);
	close(fd);
	check(umount(ROOT) == 0, "unmount unaligned punch image");
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0, "reopen unaligned punch image");
	fd = open_file(ROOT "/sample");
	check_window(fd, payload, 3 * CHUNK, start - 16, 64);
	check_window(fd, payload, 3 * CHUNK, end - 16, 64);
	check_window(fd, payload, 3 * CHUNK, 3 * CHUNK - 32, 32);
	close(fd);
	neighbor = open_file(ROOT "/before");
	check_window(neighbor, (const unsigned char *)"before", 6, 0, 6);
	close(neighbor);
	neighbor = open_file(ROOT "/z-after");
	check_window(neighbor, (const unsigned char *)"z-after", 7, 0, 7);
	close(neighbor);
	check(umount(ROOT) == 0, "unmount reopened unaligned punch image");
	detach(loop);
	free(payload);
	puts("VM: byte-range punch clips suffixes and preserves partial edge bytes");
}

static void run(void)
{
	struct stat st;
	unsigned int crc;
	const unsigned char *expected;
	FILE *crc_file;
	size_t size;
	int fd, loop;

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "mount devtmpfs");
	load("/loop.ko", "max_loop=1");
	load("/compressfs.ko", "");
	puts("VM: modules loaded");
	reject_mount("valid", 0, EROFS);
	reject_mount("bad-magic", MS_RDONLY, EUCLEAN);
	reject_mount("bad-table-crc", MS_RDONLY, EUCLEAN);
	reject_mount("bad-version", MS_RDONLY, EUCLEAN);
	reject_mount("bad-algorithm", MS_RDONLY, EUCLEAN);
	reject_mount("bad-entry-count", MS_RDONLY, EUCLEAN);
	reject_mount("bad-reserved", MS_RDONLY, EUCLEAN);
	reject_mount("duplicate-name", MS_RDONLY, EUCLEAN);
	reject_mount("overlapping-extents", MS_RDONLY, EUCLEAN);
	reject_mount("bad-extent-offset", MS_RDONLY, EUCLEAN);
	reject_mount("bad-size", MS_RDONLY, EUCLEAN);
	reject_mount("short-device", MS_RDONLY, EUCLEAN);
	reject_read("bad-payload-crc", 0, CHUNK);
	reject_read("bad-frame", 0, CHUNK);
	reject_read("short-frame", CHUNK * 2, 0);
	puts("VM: corrupt metadata, device truncation and invalid frames rejected");
	verify_codec();

	loop = attach("empty-root", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0, "empty root mount");
	list(ROOT, 3);
	check(umount(ROOT) == 0, "empty root unmount");
	detach(loop);

	fd = open_file("/fixtures/expected");
	check(fstat(fd, &st) == 0 && st.st_size > CHUNK * 2, "fixture size");
	size = st.st_size;
	expected = mmap(NULL, size, PROT_READ, MAP_PRIVATE, fd, 0);
	check(expected != MAP_FAILED, "fixture mmap");
	close(fd);
	crc_file = fopen("/fixtures/expected.crc", "r");
	check(crc_file && fscanf(crc_file, "%x", &crc) == 1, "fixture CRC32");
	fclose(crc_file);

	uint64_t prior_hi = 0, prior_lo = 0;

	loop = attach("valid", 1);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "read_workspaces=3") < 0 &&
	      errno == EINVAL, "reject a non-power-of-two workspace count");
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "max_folio_order=3") < 0 &&
	      errno == EINVAL, "reject invalid maximum folio order");
	for (int i = 0; i < 5; i++) {
		const char *options = i == 0 ? "read_workspaces=1,max_folio_order=0" :
				      i == 1 ? "read_workspaces=8,pair_readahead" : "pair_readahead";

		check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, options) == 0, "valid mount");
		int root = open_file(ROOT);
		uint64_t mount_hi = io_metric(root, "mount_id_hi");
		uint64_t mount_lo = io_metric(root, "mount_id_lo");

		check(io_metric(root, "read_workspaces") == (i == 0 ? 1U : i == 1 ? 8U : 4U),
		      "report the mounted decode workspace count");
		check(io_metric(root, "max_folio_order") == (i == 0 ? 0U : 2U),
		      "report the configured maximum folio order");
		if (i == 0)
			check(mount(LOOP, ROOT, "compressfs", MS_REMOUNT | MS_RDONLY,
				    "max_folio_order=2") < 0 && errno == EOPNOTSUPP,
			      "folio order remains fixed across remount");
		if (i == 0)
			check(mount(LOOP, ROOT, "compressfs", MS_REMOUNT | MS_RDONLY,
				    "read_workspaces=8") < 0 && errno == EOPNOTSUPP,
			      "workspace count remains fixed across remount");
		check(mount_hi != prior_hi || mount_lo != prior_lo,
		      "mount lifetime ID changes after unmount");
		prior_hi = mount_hi;
		prior_lo = mount_lo;
		list(ROOT, 31);
		verify_empty();
		verify_accounting_xattr_names();
		check(listxattr(ROOT "/empty-dir", NULL, 0) == 0, "child directory has no accounting attributes");
		fd = open_file(ROOT "/sample");
		struct space_stats stats = space_stats(fd);

		check(stats.format == 1 && stats.logical == size && stats.mapped == size &&
		      stats.raw == 0 && stats.zstd == (size + CHUNK - 1) / CHUNK &&
		      stats.stored < size && stats.allocated == stats.stored,
		      "v1 packed compression accounting");
		if (i == 0) {
			uint64_t windows = io_metric(root, "read_windows");

			check(posix_fadvise(fd, 0, 0, POSIX_FADV_RANDOM) == 0,
			      "disable speculative reads for packed frame");
			verify_nowait_read(fd, root, CHUNK, expected[CHUNK]);
			check(io_metric(root, "read_windows") == windows + 1,
			      "near-incompressible packed frame uses one read window");
			check(posix_fadvise(fd, CHUNK, CHUNK, POSIX_FADV_DONTNEED) == 0,
			      "discard folios before the readahead test");
		}
		close(fd);
		if (i == 1) {
			verify_sample(expected, size, crc);
			printf("VM: %llu large read folios filled on read-only mount\n",
			       io_metric(root, "large_read_folios"));
			fd = open_file(ROOT "/sample");
			check(posix_fadvise(fd, 0, 0, POSIX_FADV_DONTNEED) == 0,
			      "discard folios before cross-chunk readahead");
			close(fd);
		}
		verify_readahead(expected, size);
		check((io_metric(root, "readahead_pairs") > 0) == (i != 0),
		      "v1 cross-chunk readahead submits a backing pair only when enabled");
		concurrent_reads(expected, size, NULL);
		if (i != 1)
			verify_sample(expected, size, crc);
		if (i == 0)
			check(!io_metric(root, "large_read_folios"), "base-page mode fills no large folios");
		check(io_metric(root, "mount_id_hi") == mount_hi &&
		      io_metric(root, "mount_id_lo") == mount_lo, "mount ID survives reads");
		close(root);
		check(umount(ROOT) == 0, "valid unmount");
	}
	detach(loop);
	verify_multiple_files(expected, size);
	verify_v2("v2", "/fixtures/v2-expected", 26, 0);
	verify_v2("v2-bad-latest-snapshot", "/fixtures/v2-fallback-expected", 26, 1);
	verify_v2("v2-repaired-bad-latest-snapshot", "/fixtures/v2-fallback-expected", 26, 0);
	verify_v2("v2-bad-slot-zero", "/fixtures/v2-slot-one-expected", 44, 1);
	verify_v2("v2-repaired-bad-slot-zero", "/fixtures/v2-slot-one-expected", 44, 0);
	verify_v2_faults();
	if (getenv("compressfs_fsck"))
		verify_v2_conflict_copy();
	verify_payload_repair();
	verify_grown_image();
	verify_large_extent_table();
	verify_upgraded_image();
	verify_paged();
	verify_indexed();
	verify_indexed_level19();
	if (getenv("compressfs_fsck")) {
		verify_block_fsck();
		verify_block_format();
	}
	verify_v2_writes("v2", NULL);
	verify_v2_space("v2-small", NULL);
	verify_v2_writes("v2-writeback", "writeback,recompress=60");
	verify_v2_space("v2-small-writeback", "writeback");
	puts("VM: asynchronous v2 visibility, freeze, syncfs, unmount and ENOSPC verified");
	puts("VM: readahead, accounting, and sparse seeks remained coherent during overwrites");
	verify_batch();
	verify_online_recompression();
	verify_low_space_recompression();
	verify_readonly_remount();
	verify_v3();
	verify_retired_inode();
	verify_live_unlink();
	verify_orphan_recompression();
	verify_orphan_space_reuse();
	verify_tail_backfill();
	verify_punch_hole();
	verify_unaligned_punch();
	verify_nested_directories();
	puts("VM: compression accounting verified across v1, sparse v2, repair and online recompression");
	puts("VM: v2 native writes, append, truncate, fsync, remount and ENOSPC verified");
	puts("VM: v2 raw, Zstd, sparse and clipped reads, checkpoint fallback, fsck repair and errors verified");
	munmap((void *)expected, size);
	check(syscall(SYS_delete_module, "compressfs", O_NONBLOCK) == 0, "module unload");
	check(syscall(SYS_delete_module, "loop", O_NONBLOCK) == 0, "loop unload");
	puts("VM: five mount cycles, prefetched folios, concurrent/boundary reads, sequential CRC32, mmap and empty entries verified");
	puts("VM: concurrent reads across two files and module pinning verified");
}

static const char *probe_device(void)
{
	const char *device = "/dev/nvme0n1";
	char path[64];
	struct dirent *entry;
	unsigned int queues = 0;
	DIR *mq;

	if (!getenv("compressfs_nvme"))
		return "/dev/vda";

	for (unsigned int i = 0; ; i++) {
		snprintf(path, sizeof(path), "/modules/%u.ko", i);
		if (access(path, F_OK) < 0) {
			check(errno == ENOENT, "locate guest NVMe module");
			break;
		}
		load(path, "");
	}
	for (unsigned int i = 0; i < 100 && access(device, F_OK) < 0; i++)
		usleep(50000);
	check(access(device, F_OK) == 0, "enumerate NVMe namespace");
	const char *expected_sector = getenv("compressfs_nvme_sector");
	int namespace = open_file(device);
	int sector = 0;

	check(expected_sector && ioctl(namespace, BLKSSZGET, &sector) == 0 &&
	      sector == atoi(expected_sector) && close(namespace) == 0,
	      "confirm the NVMe namespace logical sector size");
	printf("VM: NVMe namespace uses %d-byte logical sectors\n", sector);

	check(mkdir("/sys", 0700) == 0, "create sysfs mount point");
	check(mount("sysfs", "/sys", "sysfs", 0, NULL) == 0, "mount sysfs");
	const char *powercut = getenv("compressfs_powercut");

	if (powercut && (!strncmp(powercut, "paged-", 6) ||
			 !strncmp(powercut, "indexed-punch-", 14) ||
			 !strncmp(powercut, "indexed-symlink-", 16)) && strstr(powercut, "-fault")) {
		int retries = open("/sys/module/nvme_core/parameters/max_retries", O_WRONLY);

		check(retries >= 0 && write(retries, "0", 1) == 1 && close(retries) == 0,
		      "disable NVMe retries for the one-shot flush fault");
	}
	mq = opendir("/sys/block/nvme0n1/mq");
	check(mq != NULL, "open NVMe blk-mq directory");
	while ((entry = readdir(mq)))
		if (entry->d_name[0] >= '0' && entry->d_name[0] <= '9')
			queues++;
	closedir(mq);
	check(umount("/sys") == 0, "unmount sysfs");
	check(queues >= 2, "NVMe namespace exposes at least two hardware queues");
	printf("VM: NVMe namespace has %u blk-mq hardware queues\n", queues);
	return device;
}

static void orphan_recovery_fault(void)
{
	const char *device;
	int fd, root;

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "orphan-fault devtmpfs");
	load("/compressfs.ko", "");
	device = probe_device();
	fd = open_file(device);
	check(checkpoint_sequence(fd) == 2, "start at interrupted orphan rotation");
	check(mount(device, ROOT, "compressfs", 0, NULL) < 0 && errno == EIO,
	      "orphan rotation failure aborts writable mount with EIO");
	close(fd);

	check(mount(device, ROOT, "compressfs", MS_RDONLY, NULL) == 0,
	      "read-only mount after failed orphan rotation");
	check(open(ROOT "/sample", O_RDONLY) < 0 && errno == ENOENT,
	      "retired file stays absent after failed rotation");
	close(open_file(ROOT "/next"));
	root = open_file(ROOT);
	check(space_stats(root).sequence == 2 &&
	      report_metric(root, STATS_XATTR, "retained_only_bytes") == 4096 &&
	      report_metric(root, STATS_XATTR, "free_data_bytes") == 0,
	      "prior checkpoint remains active and the orphan block stays pinned");
	close(root);
	check(umount(ROOT) == 0, "unmount after failed orphan rotation");
	check(syscall(SYS_delete_module, "compressfs", O_NONBLOCK) == 0,
	      "unload after failed orphan rotation");
	puts("COMPRESSFS_CUT_AFTER_ORPHAN_RECOVERY_ERROR");
	for (;;)
		pause();
}

static void namespace_fault(int renaming)
{
	int dir;

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "namespace-fault devtmpfs");
	load("/compressfs.ko", "");
	check(mount(probe_device(), ROOT, "compressfs", 0, NULL) == 0, "namespace-fault mount");
	if (renaming) {
		check(rename(ROOT "/sample", ROOT "/failed-name") < 0 && errno == EIO,
		      "failed checkpoint reports rename EIO");
		close(open_file(ROOT "/sample"));
	} else {
		check(open(ROOT "/failed-name", O_CREAT | O_EXCL | O_RDWR, 0600) < 0 &&
		      errno == EIO, "failed checkpoint reports create EIO");
	}
	check(open(ROOT "/failed-name", O_RDONLY) < 0 && errno == ENOENT,
	      "failed namespace mutation stays invisible");
	dir = open_file(ROOT);
	check(fsync(dir) < 0 && errno == EIO, "directory fsync reports failed transaction");
	close(dir);
	puts("COMPRESSFS_CUT_AFTER_NAMESPACE_ERROR");
	for (;;)
		pause();
}

static void punch_fault(void)
{
	unsigned char *payload = malloc(3 * CHUNK);
	struct space_stats before, after;
	struct stat st;
	int fd;

	check(payload != NULL, "allocate punch-fault expected data");
	memset(payload, 'P', 3 * CHUNK);
	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "punch-fault devtmpfs");
	load("/compressfs.ko", "");
	check(mount(probe_device(), ROOT, "compressfs", 0, NULL) == 0, "punch-fault mount");
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0, "open punch-fault file");
	before = space_stats(fd);
	check(before.sequence == 1 && before.raw == 3, "seeded punch-fault checkpoint");
	check_window(fd, payload, 3 * CHUNK, CHUNK - 32, 64);
	check(fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE,
			CHUNK - 17, CHUNK + 36) < 0 && errno == EIO,
	      "publication fault reports punch EIO");
	after = space_stats(fd);
	check(after.sequence == before.sequence && after.raw == before.raw &&
	      after.frozen && !after.pending, "failed punch keeps committed mappings");
	check(fstat(fd, &st) == 0 && st.st_size == 3 * CHUNK &&
	      lseek(fd, 0, SEEK_HOLE) == 3 * CHUNK, "failed punch keeps size and sparse view");
	for (size_t offset = 0; offset < 3 * CHUNK; offset += 4096)
		check_window(fd, payload, 3 * CHUNK, offset, 4096);
	check(fsync(fd) < 0 && errno == EIO, "failed punch reported by fsync");
	puts("COMPRESSFS_CUT_AFTER_PUNCH_ERROR");
	for (;;)
		pause();
}

static void verify_indexed_partition_file(mode_t expected_mode)
{
	struct stat info, directory;
	char data[8];
	int fd = open_file(ROOT "/work/output");

	check(fstat(fd, &info) == 0 && (info.st_mode & 0777) == expected_mode &&
	      info.st_mtim.tv_sec > 0 && info.st_ctim.tv_sec > 0 &&
	      info.st_nlink == 1 && read(fd, data, sizeof(data)) == 7 &&
	      !memcmp(data, "persist", 7), "verify persisted indexed file and metadata");
	check(stat(ROOT "/work", &directory) == 0 && directory.st_mtim.tv_sec > 0 &&
	      directory.st_ctim.tv_sec > 0, "recover indexed directory creation timestamps");
	close(fd);
}

static void expect_partition_command(char *const argv[], int expected)
{
	pid_t child = fork();
	int status;

	check(child >= 0, "fork partition command");
	if (!child) {
		execv(argv[0], argv);
		perror(argv[0]);
		_exit(127);
	}
	check(waitpid(child, &status, 0) == child, "wait for partition command");
	if (!WIFEXITED(status) || WEXITSTATUS(status) != expected)
		fprintf(stderr, "%s failed with wait status %#x\n", argv[0], status);
	check(WIFEXITED(status) && WEXITSTATUS(status) == expected, argv[0]);
}

static void run_partition_command(char *const argv[])
{
	expect_partition_command(argv, 0);
}

static uint64_t monotonic_ns(void);

static void run_partition_lean(char *const argv[])
{
	check((mkdir("/proc", 0755) == 0 || errno == EEXIST) &&
	      mount("proc", "/proc", "proc", 0, NULL) == 0,
	      "mount procfs so Lean can locate its executable");
	run_partition_command(argv);
	check(umount("/proc") == 0, "unmount Lean procfs");
}

static void consume_partition_lean(void)
{
	char *consume[] = {"/opt/lean/bin/lean", "--root=/fixtures",
		"/fixtures/Consumer.lean", NULL};

	check(setenv("LEAN_PATH", ROOT "/work/lean", 1) == 0, "set the isolated Lean import path");
	run_partition_lean(consume);
}

static void compare_lean_output(const char *path, const char *reference)
{
	int compiled = open_file(path);
	int baseline = open_file(reference);
	struct stat actual, expected;
	unsigned char bytes[4096], want[4096];

	check(fstat(compiled, &actual) == 0 && fstat(baseline, &expected) == 0 &&
	      actual.st_size == expected.st_size, "Lean output size matches the guest RAM reference");
	for (off_t offset = 0; offset < expected.st_size; offset += sizeof(bytes)) {
		size_t length = expected.st_size - offset < (off_t)sizeof(bytes) ?
			(size_t)(expected.st_size - offset) : sizeof(bytes);

		check(pread(compiled, bytes, length, offset) == (ssize_t)length &&
		      pread(baseline, want, length, offset) == (ssize_t)length &&
		      !memcmp(bytes, want, length), "Lean output matches the guest RAM reference byte for byte");
	}
	close(baseline);
	close(compiled);
}

static void compare_partition_lean_outputs(void)
{
	compare_lean_output(ROOT "/work/lean/Fixture.olean", "/lean-reference/Fixture.olean");
	compare_lean_output(ROOT "/work/lean/Fixture.ilean", "/lean-reference/Fixture.ilean");
	compare_lean_output(ROOT "/work/lean/Fixture.c", "/lean-reference/Fixture.c");
}

static void lean_output_checksums(const char *directory, uint32_t sums[3])
{
	const char *const names[] = {"Fixture.olean", "Fixture.ilean", "Fixture.c"};
	unsigned char bytes[4096];
	char path[128];

	for (size_t file = 0; file < 3; file++) {
		int length = snprintf(path, sizeof(path), "%s/%s", directory, names[file]);
		check(length > 0 && (size_t)length < sizeof(path), "build the Lean checksum path");
		int fd = open_file(path);
		uint32_t crc = UINT32_MAX;
		ssize_t count;

		while ((count = read(fd, bytes, sizeof(bytes))) > 0) {
			for (ssize_t i = 0; i < count; i++) {
				crc ^= bytes[i];
				for (unsigned int bit = 0; bit < 8; bit++)
					crc = (crc >> 1) ^ (0xedb88320u & -(crc & 1));
			}
		}
		check(count == 0 && close(fd) == 0, "checksum the complete Lean output");
		sums[file] = ~crc;
	}
}

static void verify_partition_lean(void)
{
	char *compile[] = {"/opt/lean/bin/lean", "--root=/fixtures", "-o",
		ROOT "/work/lean/Fixture.olean", "-i", ROOT "/work/lean/Fixture.ilean",
		"-c", ROOT "/work/lean/Fixture.c", "/fixtures/Fixture.lean", NULL};
	int root = open_file(ROOT);
	uint64_t logical = 0, allocated = 0;
	const char *count = getenv("compressfs_lean_builds");
	char *end = NULL;
	unsigned long builds = count ? strtoul(count, &end, 10) : 0;

	check(count && end && !*end && builds > 0 && builds <= UINT32_MAX,
	      "select the number of isolated Lean builds");
	check(mkdir(ROOT "/work/lean", 0755) == 0, "prepare the isolated Lean build directory");
	uint64_t before_low = io_metric(root, "write_bytes");
	record_volume_sample("/lean.sqlite");
	uint64_t before_high = io_metric(root, "write_bytes");
	uint64_t start = monotonic_ns();
	for (unsigned long build = 0; build < builds; build++) {
		uint64_t sequence = report_metric(root, STATS_XATTR, "sequence");
		run_partition_lean(compile);
		check(report_metric(root, STATS_XATTR, "sequence") > sequence,
		      "each Lean build publishes a new checkpoint");
		printf("VM: Lean build %lu of %lu published\n", build + 1, builds);
	}
	uint64_t compile_ns = monotonic_ns() - start;
	const char *outputs[] = {
		ROOT "/work/lean/Fixture.olean", ROOT "/work/lean/Fixture.ilean", ROOT "/work/lean/Fixture.c",
	};
	for (size_t i = 0; i < sizeof(outputs) / sizeof(outputs[0]); i++) {
		struct stat st;
		int fd = open_file(outputs[i]);

		check(fstat(fd, &st) == 0 && st.st_size > 0 && fsync(fd) == 0 && close(fd) == 0,
		      "sync a nonempty Lean output on CompressFS");
		logical += st.st_size;
		allocated += (uint64_t)st.st_blocks * 512;
		if (i == 0) {
			check(st.st_size > CHUNK && st.st_blocks > 0 && st.st_blocks * 512 < st.st_size,
			      "the Lean object spans compression chunks and saves disk blocks");
			printf("VM: Lean object occupies %lld bytes for %lld logical bytes\n",
			       (long long)st.st_blocks * 512, (long long)st.st_size);
		}
	}
	int directory = open_file(ROOT "/work/lean");
	check(fsync(directory) == 0 && close(directory) == 0, "sync the Lean output directory");
	uint64_t after_low = io_metric(root, "write_bytes");
	record_volume_sample("/lean.sqlite");
	uint64_t after_high = io_metric(root, "write_bytes");
	export_stats("/lean.sqlite", "/lean-delta.jsonl", true);
	char *line = NULL;
	size_t capacity = 0;
	FILE *delta = fopen("/lean-delta.jsonl", "r");

	check(delta && getline(&line, &capacity, delta) > 0, "read the Lean accounting delta");
	const char *field = strstr(line, "\"write_bytes\":\"");
	unsigned long long written = 0;
	char quote;

	check(field && sscanf(field, "\"write_bytes\":\"%llu%c", &written, &quote) == 2 && quote == '"' &&
	      written && written >= after_low - before_high && written <= after_high - before_low,
	      "SQLite backing writes match the counters bracketing the Lean samples");
	check(fclose(delta) == 0, "close the Lean accounting delta");
	free(line);
	close(root);
	printf("VM: %lu Lean build(s) took %llu ms, %llu logical output bytes, %llu allocated output bytes, "
	       "%llu backing write bytes\n", builds, (unsigned long long)(compile_ns / 1000000),
	       (unsigned long long)logical, (unsigned long long)allocated, written);
	char *reference[] = {"/opt/lean/bin/lean", "--root=/fixtures", "-o",
		"/lean-reference/Fixture.olean", "-i", "/lean-reference/Fixture.ilean",
		"-c", "/lean-reference/Fixture.c", "/fixtures/Fixture.lean", NULL};

	check(mkdir("/lean-reference", 0755) == 0, "create the RAM-backed Lean reference directory");
	run_partition_lean(reference);
	compare_partition_lean_outputs();
	puts("VM: all three Lean outputs match the guest RAM reference");
	uint32_t reference_sums[3];
	lean_output_checksums("/lean-reference", reference_sums);
	printf("COMPRESSFS_LEAN_REFERENCE_CRC=%08x,%08x,%08x\n",
	       reference_sums[0], reference_sums[1], reference_sums[2]);
	consume_partition_lean();
	puts("COMPRESSFS_LEAN_BUILD_PASS");
}

static void partition_namespace_churn(const char *device)
{
	enum { FILES = 240, NAME_BYTES = 255 };
	struct timespec start, end;
	char path[NAME_BYTES + 1], changed[NAME_BYTES + 1];
	int dir, root = open_file(ROOT);
	struct stat info;
	unsigned long long reads = io_metric(root, "read_windows");

	check(mkdir(ROOT "/churn", 0755) == 0, "create NVMe churn directory");
	/* Read the staged inode and directory leaves. The populated extent root is shared. */
	check(io_metric(root, "read_windows") - reads <= 2,
	      "namespace mutation skips reading the unchanged extent tree");
	dir = open_file(ROOT "/churn");
	check(clock_gettime(CLOCK_MONOTONIC, &start) == 0, "start NVMe create timer");
	for (unsigned int i = 0; i < FILES; i++) {
		unsigned long long written, windows;

		if (i == FILES - 1)
			check(fchmodat(dir, changed, 0640, 0) == 0,
			      "edit a middle inode leaf before namespace staging");
		written = i == FILES - 1 ? io_metric(root, "write_bytes") : 0;
		windows = i == FILES - 1 ? io_metric(root, "write_windows") : 0;

		int length = snprintf(path, sizeof(path), "entry-%03u", i);

		memset(path + length, 'x', NAME_BYTES - length);
		path[NAME_BYTES] = 0;
		if (i == FILES / 2)
			memcpy(changed, path, sizeof(changed));
		int fd = openat(dir, path, O_CREAT | O_EXCL | O_WRONLY, 0600);

		check(fd >= 0 && close(fd) == 0, "create file in expanding NVMe namespace");
		/* Two inode leaves, an inode branch, one directory leaf,
		 * two directory branches, and the checkpoint slot.
		 */
		if (i == FILES - 1) {
			written = io_metric(root, "write_bytes") - written;
			windows = io_metric(root, "write_windows") - windows;
			printf("VM: indexed namespace append wrote %llu bytes in %llu windows\n",
			       written, windows);
			check(written <= 7 * 4096,
			      "appending a name reuses unchanged inode leaves, directory leaves, and a branch");
			check(windows <= 2,
			      "appending a name batches its namespace pages before publishing the slot");
		}
	}
	check(fsync(dir) == 0 && clock_gettime(CLOCK_MONOTONIC, &end) == 0,
	      "sync the expanded NVMe namespace");
	printf("VM: indexed NVMe create and sync %u files in %lld ms\n", FILES,
	       (long long)(end.tv_sec - start.tv_sec) * 1000 +
	       (end.tv_nsec - start.tv_nsec) / 1000000);

	check(close(dir) == 0 && close(root) == 0 && umount(ROOT) == 0 &&
	      mount(device, ROOT, "compressfs", 0, "verify_allocations,pair_readahead") == 0,
	      "remount the expanded NVMe namespace");
	dir = open_file(ROOT "/churn");
	check(fstatat(dir, changed, &info, 0) == 0 && (info.st_mode & 0777) == 0640,
	      "remount preserves a chmod on a reused inode leaf");
	check(clock_gettime(CLOCK_MONOTONIC, &start) == 0, "start NVMe unlink timer");
	/* Delete out of key order to exercise the first, middle and last leaves. */
	for (unsigned int i = 0; i < FILES; i++) {
		int length = snprintf(path, sizeof(path), "entry-%03u", (i * 73) % FILES);

		memset(path + length, 'x', NAME_BYTES - length);
		path[NAME_BYTES] = 0;
		check(unlinkat(dir, path, 0) == 0, "unlink from branching NVMe namespace");
	}
	check(fsync(dir) == 0 && clock_gettime(CLOCK_MONOTONIC, &end) == 0,
	      "sync the contracted NVMe namespace");
	printf("VM: indexed NVMe unlink and sync %u files in %lld ms\n", FILES,
	       (long long)(end.tv_sec - start.tv_sec) * 1000 +
	       (end.tv_nsec - start.tv_nsec) / 1000000);
	check(close(dir) == 0 && rmdir(ROOT "/churn") == 0, "remove empty NVMe churn directory");
}

static void verify_partition_sparse_file(void)
{
	const off_t tail = 16 * CHUNK;
	struct stat info;
	char bytes[8];
	int fd = open_file(ROOT "/work/sparse-copy");

	check(fstat(fd, &info) == 0 && info.st_size == tail + 4 &&
	      (info.st_mode & 0777) == 0640 &&
	      lseek(fd, CHUNK, SEEK_HOLE) == CHUNK &&
	      lseek(fd, CHUNK, SEEK_DATA) == tail &&
	      pread(fd, bytes, sizeof(bytes), 0) == sizeof(bytes) &&
	      !memcmp(bytes, "head\0\0\0\0", sizeof(bytes)) &&
	      pread(fd, bytes, 4, tail) == 4 && !memcmp(bytes, "tail", 4),
	      "sparse partition file preserves its mode, logical size, hole and contents");
	check(close(fd) == 0, "close the sparse partition file");
}

static const struct timespec indexed_boundary_times[] = {
	{-9223372037LL, 145224192},
	{9223372036LL, 854775807},
};

static void verify_partition_boundary_times(void)
{
	struct stat info;

	check(stat(ROOT "/work/sparse-copy", &info) == 0 &&
	      info.st_atim.tv_sec == indexed_boundary_times[0].tv_sec &&
	      info.st_atim.tv_nsec == indexed_boundary_times[0].tv_nsec &&
	      info.st_mtim.tv_sec == indexed_boundary_times[1].tv_sec &&
	      info.st_mtim.tv_nsec == indexed_boundary_times[1].tv_nsec,
	      "reopened sparse file preserves both timestamp endpoints");
}

static void partition_sparse_copy(void)
{
	const off_t tail = 16 * CHUNK;
	char *copy[] = {"/bin/cp", "--sparse=always", "/sparse-input",
			ROOT "/work/sparse-copy", NULL};
	char *move[] = {"/bin/mv", "/sparse-input", ROOT "/work/sparse-copy", NULL};
	int fd = open("/sparse-input", O_CREAT | O_EXCL | O_RDWR, 0640);

	check(fd >= 0 && write(fd, "head", 4) == 4 &&
	      pwrite(fd, "tail", 4, tail) == 4 && close(fd) == 0,
	      "create a sparse input larger than the NVMe partition");
	run_partition_command(copy);
	verify_partition_sparse_file();
	run_partition_command(move);
	check(access("/sparse-input", F_OK) < 0 && errno == ENOENT,
	      "cross-filesystem mv removes the source after copying");
	verify_partition_sparse_file();
	puts("VM: cp and cross-filesystem mv preserve sparse files on NVMe");
}

static void verify_partition_short_write(void)
{
	const off_t start = CHUNK - 4;
	char prefix[] = "crossing-data";
	void *fault = mmap(NULL, 4096, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	struct iovec input[] = {
		{ .iov_base = prefix, .iov_len = sizeof(prefix) - 1 },
		{ .iov_base = fault, .iov_len = 4096 },
	};
	const off_t end = start + sizeof(prefix) - 1;
	struct stat st;
	int fd = open(ROOT "/work/short-write", O_CREAT | O_EXCL | O_RDWR, 0644);

	check(fd >= 0 && fault != MAP_FAILED, "set up indexed copy fault");
	check(lseek(fd, start, SEEK_SET) == start, "seek just before indexed chunk boundary");
	check(writev(fd, input, 2) == sizeof(prefix) - 1,
	      "indexed writev accepts only the copyable prefix across a chunk boundary");
	check(lseek(fd, 0, SEEK_CUR) == end, "advance by accepted indexed prefix");
	check(writev(fd, &input[1], 1) < 0 && errno == EFAULT &&
	      lseek(fd, 0, SEEK_CUR) == end && fstat(fd, &st) == 0 && st.st_size == end,
	      "indexed fault at first byte changes neither offset nor file size");
	check(fsync(fd) == 0 && close(fd) == 0, "sync the indexed copy prefix");
	check(munmap(fault, 4096) == 0, "unmap indexed faulting buffer");
}

static void verify_partition_short_write_data(void)
{
	const char expected[] = "\0crossing-data";
	const off_t start = CHUNK - 5;
	char actual[sizeof(expected)];
	struct stat st;
	int fd = open_file(ROOT "/work/short-write");

	check(fstat(fd, &st) == 0 && st.st_size == start + sizeof(expected) - 1 &&
	      pread(fd, actual, sizeof(actual), start) == sizeof(expected) - 1 &&
	      !memcmp(actual, expected, sizeof(expected) - 1),
	      "remount preserves the exact indexed short-write prefix and preceding zero");
	close(fd);
	puts("VM: indexed short write across a chunk boundary verified after remount");
}

static void race_indexed_splice(int fd, off_t start)
{
	const char *const patterns[] = { "AAAAAAAA", "BBBBBBBB" };
	int ready[2], status;
	char byte;

	check(pwrite(fd, patterns[0], 8, start) == 8 && pipe(ready) == 0,
	      "prepare indexed splice race");
	pid_t child = fork();

	check(child >= 0, "fork the indexed splice reader");
	if (!child) {
		int queue[2];
		char data[8];

		close(ready[0]);
		check(pipe(queue) == 0 && write(ready[1], "r", 1) == 1,
		      "start indexed splice reader");
		close(ready[1]);
		for (int i = 0; i < 64; i++) {
			off_t offset = start;

			check(splice(fd, &offset, queue[1], NULL, sizeof(data), 0) == sizeof(data) &&
			      read(queue[0], data, sizeof(data)) == sizeof(data) &&
			      (!memcmp(data, patterns[0], sizeof(data)) ||
			       !memcmp(data, patterns[1], sizeof(data))),
			      "indexed splice returns one complete overwrite generation");
			usleep(1000);
		}
		close(queue[0]);
		close(queue[1]);
		_exit(0);
	}
	close(ready[1]);
	check(read(ready[0], &byte, 1) == 1, "wait for indexed splice reader");
	close(ready[0]);
	for (int i = 0; i < 32; i++)
		check(pwrite(fd, patterns[(i + 1) % 2], 8, start) == 8, "overwrite indexed splice source");
	check(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0,
	      "indexed splice reader completed");
}

static void partition_range_copy(void)
{
	const off_t start = CHUNK - 4;
	const off_t duplicate = 2 * CHUNK;
	off_t from = start, to = start;
	char bytes[8];
	int source = open_file(ROOT "/sample");
	int target = open(ROOT "/work/range-copy", O_CREAT | O_EXCL | O_RDWR, 0644);

	check(target >= 0, "open the indexed range-copy destination");
	check(pwrite(target, "oldbytes", sizeof(bytes), start) == sizeof(bytes) &&
	      pread(target, bytes, sizeof(bytes), start) == sizeof(bytes) &&
	      !memcmp(bytes, "oldbytes", sizeof(bytes)),
	      "cache the indexed range-copy destination before replacement");
	check(copy_file_range(source, &from, target, &to, sizeof(bytes), 0) ==
	      sizeof(bytes) && from == start + sizeof(bytes) && to == from,
	      "copy_file_range crosses compressed chunks on NVMe");
	check(fsync(target) == 0 &&
	      pread(target, bytes, sizeof(bytes), start) == sizeof(bytes) &&
	      !memcmp(bytes, "IIIItail", sizeof(bytes)),
	      "range copy preserves decoded data in the indexed destination");
	from = start;
	to = start + 1;
	check(copy_file_range(target, &from, target, &to, sizeof(bytes) - 1, 0) < 0 &&
	      errno == EINVAL && from == start && to == start + 1,
	      "overlapping same-inode range copy preserves both offsets");
	to = duplicate;
	check(copy_file_range(target, &from, target, &to, sizeof(bytes), 0) == sizeof(bytes) &&
	      from == start + sizeof(bytes) && to == duplicate + sizeof(bytes) &&
	      lseek(target, start + sizeof(bytes), SEEK_HOLE) == start + sizeof(bytes) &&
	      lseek(target, start + sizeof(bytes), SEEK_DATA) == duplicate,
	      "nonoverlapping same-inode range copy preserves the intervening hole");
	int output = memfd_create("indexed-sendfile", MFD_CLOEXEC);
	off_t send_offset = duplicate;

	check(output >= 0 && sendfile(output, target, &send_offset, sizeof(bytes)) == sizeof(bytes) &&
	      send_offset == duplicate + sizeof(bytes) &&
	      pread(output, bytes, sizeof(bytes), 0) == sizeof(bytes) &&
	      !memcmp(bytes, "IIIItail", sizeof(bytes)) && close(output) == 0,
	      "sendfile streams the copied range to a different filesystem");
	int root = open_file(ROOT);
	int queued[2];
	off_t queued_at = start;
	unsigned long long delivered = io_metric(root, "read_iter_bytes");

	check(pipe(queued) == 0 &&
	      splice(target, &queued_at, queued[1], NULL, sizeof(bytes), 0) == sizeof(bytes) &&
	      io_metric(root, "read_iter_bytes") - delivered == sizeof(bytes),
	      "indexed writable splice uses the serialized read path");
	check(pwrite(target, "newbytes", sizeof(bytes), start) == sizeof(bytes) &&
	      read(queued[0], bytes, sizeof(bytes)) == sizeof(bytes) &&
	      !memcmp(bytes, "IIIItail", sizeof(bytes)),
	      "queued indexed splice data survives a source overwrite");
	close(queued[0]);
	close(queued[1]);
	close(root);
	race_indexed_splice(target, start);
	void *inaccessible = mmap(NULL, 4096, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	struct iovec partial[] = {
		{ .iov_base = "done", .iov_len = 4 },
		{ .iov_base = inaccessible, .iov_len = 4 },
	};
	const off_t fault_at = 4 * CHUNK - 4;

	check(inaccessible != MAP_FAILED && pwritev(target, partial, 2, fault_at) == 4 &&
	      fsync(target) == 0 && pread(target, bytes, sizeof(bytes), fault_at) == 4 &&
	      !memcmp(bytes, "done", 4) && munmap(inaccessible, 4096) == 0,
	      "indexed pwritev returns the committed prefix after a later user-memory fault");
	check(close(target) == 0 && close(source) == 0 &&
	      unlink(ROOT "/work/range-copy") == 0, "remove the range copy fixture");
}

static uint32_t indexed_model_next(uint32_t *state)
{
	*state = *state * UINT32_C(1664525) + UINT32_C(1013904223);
	return *state >> 8;
}

static void check_indexed_model(int fd, const unsigned char *expected,
				 size_t size, unsigned int step)
{
	struct stat st;

	check(fstat(fd, &st) == 0 && st.st_size == (off_t)size,
	      "indexed model file size");
	check_window(fd, expected, size, size, 1);
	if (size) {
		void *mapping = mmap(NULL, size, PROT_READ, MAP_SHARED, fd, 0);

		check(mapping != MAP_FAILED, "map indexed model file through O_RDWR");
		check(mprotect(mapping, size, PROT_READ | PROT_WRITE) == -1 && errno == EACCES,
		      "indexed shared mapping cannot acquire write access");
		if (memcmp(mapping, expected, size)) {
			const unsigned char *actual = mapping;
			size_t mismatch = 0;

			while (actual[mismatch] == expected[mismatch])
				mismatch++;
			fprintf(stderr, "Indexed model step %u, offset %zu, expected %u, read %u\n",
				step, mismatch, expected[mismatch], actual[mismatch]);
			check(0, "indexed model shared read mapping contents");
		}
		check(munmap(mapping, size) == 0, "release indexed model mapping");
	}
}

static void partition_indexed_model(const char *device)
{
	const char *path = ROOT "/work/io-model";
	const size_t capacity = 4 * CHUNK;
	unsigned char *expected = calloc(1, capacity);
	unsigned char input[8192];
	uint32_t seed = UINT32_C(0x52c0ffee);
	size_t size = 0;
	int fd = open(path, O_CREAT | O_EXCL | O_RDWR, 0600);

	check(expected && fd >= 0, "initialize indexed I/O model");
	for (unsigned int step = 0; step < 96; step++) {
		size_t offset = indexed_model_next(&seed) % (capacity - sizeof(input));
		size_t length = 1 + indexed_model_next(&seed) % sizeof(input);

		switch (step % 4) {
		case 0:
		case 1:
			if (step % 4 == 0)
				offset = (1 + step / 4 % 3) * CHUNK - length / 2;
			memset(input, step + 1, length);
			check(pwrite(fd, input, length, offset) == (ssize_t)length,
			      "write indexed model range");
			memcpy(expected + offset, input, length);
			if (offset + length > size)
				size = offset + length;
			break;
		case 2:
			check(ftruncate(fd, offset) == 0, "truncate indexed model file");
			if (offset < size)
				memset(expected + offset, 0, size - offset);
			size = offset;
			break;
		case 3:
			check(fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE,
					offset, length) == 0, "punch indexed model range");
			if (offset < size)
				memset(expected + offset, 0, length < size - offset ?
				       length : size - offset);
			break;
		}
		check_indexed_model(fd, expected, size, step);
		if (step % 24 == 23) {
			check(fsync(fd) == 0 && close(fd) == 0 && umount(ROOT) == 0,
			      "sync and unmount the indexed model file");
			check(mount(device, ROOT, "compressfs", 0, "pair_readahead") == 0,
			      "remount for indexed model verification");
			fd = open(path, O_RDWR);
			check(fd >= 0, "reopen indexed model file");
			check_indexed_model(fd, expected, size, step);
		}
	}
	check(close(fd) == 0 && unlink(path) == 0, "remove indexed model file");
	free(expected);
	puts("VM: indexed I/O model matched after 96 mutations and four remounts");
}

enum {
	APPEND_WRITERS = 4,
	APPEND_RECORDS = 8,
	APPEND_RECORD_SIZE = 512,
	APPEND_START = CHUNK - 17,
};

static void verify_indexed_append(const char *path)
{
	unsigned int next[APPEND_WRITERS] = {};
	unsigned char record[APPEND_RECORD_SIZE];
	struct stat st;
	off_t offset = APPEND_START;
	int fd = open_file(path);

	check(fstat(fd, &st) == 0 &&
	      st.st_size == APPEND_START + APPEND_WRITERS * APPEND_RECORDS * APPEND_RECORD_SIZE,
	      "indexed concurrent append preserves every record");
	check(pread(fd, record, 2, APPEND_START - 2) == 2 &&
	      record[0] == 0 && record[1] == 'P',
	      "indexed positional overwrite preserves the preceding sparse byte");
	while (offset < st.st_size) {
		check(pread(fd, record, sizeof(record), offset) == sizeof(record),
		      "read indexed append record");
		check(record[0] != 0, "indexed append leaves no gap between records");
		unsigned int writer = (record[0] - 1) / APPEND_RECORDS;
		unsigned int sequence = (record[0] - 1) % APPEND_RECORDS;

		check(writer < APPEND_WRITERS && sequence == next[writer]++,
		      "indexed append keeps each writer's records in order");
		for (size_t i = 1; i < sizeof(record); i++)
			check(record[i] == record[0], "indexed append does not interleave records");
		offset += sizeof(record);
	}
	for (unsigned int writer = 0; writer < APPEND_WRITERS; writer++)
		check(next[writer] == APPEND_RECORDS, "read all indexed records from each writer");
	check(close(fd) == 0, "close indexed append reader");
}

static void partition_indexed_append(const char *device)
{
	const char *path = ROOT "/work/append-race";
	pid_t children[APPEND_WRITERS];
	int start[2];
	int fd = open(path, O_CREAT | O_EXCL | O_RDWR, 0600);

	check(fd >= 0 && ftruncate(fd, APPEND_START) == 0 && close(fd) == 0 &&
	      pipe(start) == 0, "prepare indexed concurrent append");
	for (unsigned int writer = 0; writer < APPEND_WRITERS; writer++) {
		children[writer] = fork();
		check(children[writer] >= 0, "fork indexed append writer");
		if (children[writer] == 0) {
			bool use_flag = writer % 2;
			unsigned char record[APPEND_RECORD_SIZE];
			struct iovec vectors[] = {
				{ .iov_base = record, .iov_len = 113 },
				{ .iov_base = record + 113, .iov_len = sizeof(record) - 113 },
			};
			char ready;

			close(start[1]);
			fd = open(path, O_WRONLY | (use_flag ? 0 : O_APPEND));
			check(fd >= 0 && read(start[0], &ready, 1) == 1 && close(start[0]) == 0,
			      "start indexed append writer");
			for (unsigned int sequence = 0; sequence < APPEND_RECORDS; sequence++) {
				memset(record, 1 + writer * APPEND_RECORDS + sequence, sizeof(record));
				ssize_t written = use_flag ? pwritev2(fd, vectors, 2, 0, RWF_APPEND) :
							     writev(fd, vectors, 2);

				check(written == sizeof(record), "write complete indexed append record");
			}
			check((!use_flag || lseek(fd, 0, SEEK_CUR) == 0) &&
			      fsync(fd) == 0 && close(fd) == 0,
			      "sync indexed append and preserve positional descriptor offset");
			_exit(0);
		}
	}
	check(close(start[0]) == 0 && write(start[1], "go!!", APPEND_WRITERS) == APPEND_WRITERS &&
	      close(start[1]) == 0, "release indexed append writers");
	for (unsigned int writer = 0; writer < APPEND_WRITERS; writer++) {
		int status;

		check(waitpid(children[writer], &status, 0) == children[writer] &&
		      WIFEXITED(status) && WEXITSTATUS(status) == 0, "join indexed append writer");
	}
	fd = open(path, O_RDWR | O_APPEND);
	struct iovec positional = { .iov_base = "P", .iov_len = 1 };

	check(fd >= 0 && pwritev2(fd, &positional, 1, APPEND_START - 1, RWF_NOAPPEND) == 1 &&
	      lseek(fd, 0, SEEK_CUR) == 0 && fsync(fd) == 0 && close(fd) == 0,
	      "RWF_NOAPPEND overwrites at the specified offset of an append descriptor");
	verify_indexed_append(path);
	check(umount(ROOT) == 0 && mount(device, ROOT, "compressfs", 0, "pair_readahead") == 0,
	      "remount indexed append file");
	verify_indexed_append(path);
	check(unlink(path) == 0, "remove indexed append fixture");
	puts("VM: indexed O_APPEND, RWF_APPEND and RWF_NOAPPEND survived remount");
}

static void partition_indexed_file_locks(void)
{
	const char *original = ROOT "/work/locked";
	const char *alias = ROOT "/work/locked-alias";
	const char *renamed = ROOT "/work/locked-renamed";
	struct flock range = { .l_type = F_WRLCK, .l_whence = SEEK_SET, .l_len = 4096 };
	struct stat before, after;
	int owner = open(original, O_CREAT | O_EXCL | O_RDWR, 0600);

	check(owner >= 0 && fstat(owner, &before) == 0 &&
	      fcntl(owner, F_OFD_SETLK, &range) == 0 &&
	      flock(owner, LOCK_EX | LOCK_NB) == 0, "lock a new indexed inode");
	check(link(original, alias) == 0 && rename(alias, renamed) == 0 &&
	      unlink(original) == 0, "rename an indexed hard link and remove the original name");
	int contender = open(renamed, O_RDWR);

	check(contender >= 0 && fstat(contender, &after) == 0 &&
	      after.st_ino == before.st_ino && after.st_nlink == 1,
	      "reopen the same locked inode through its remaining name");
	check(fcntl(contender, F_OFD_SETLK, &range) < 0 && errno == EAGAIN,
	      "indexed OFD lock survives the namespace changes");
	check(flock(contender, LOCK_EX | LOCK_NB) < 0 && errno == EWOULDBLOCK,
	      "indexed flock survives the namespace changes");
	check(close(owner) == 0 && fcntl(contender, F_OFD_SETLK, &range) == 0 &&
	      flock(contender, LOCK_EX | LOCK_NB) == 0,
	      "closing the owning file description releases both locks");
	check(close(contender) == 0 && unlink(renamed) == 0, "remove the lock fixture");
}

enum { PARTITION_ARTIFACT_GENERATIONS = 8 };

static void verify_partition_artifact(int fd, unsigned int generation)
{
	const size_t length = CHUNK + 8;
	unsigned char *bytes = malloc(length);
	struct stat st;

	check(bytes && fstat(fd, &st) == 0 && st.st_size == (off_t)length &&
	      pread(fd, bytes, length, 0) == (ssize_t)length,
	      "read the complete published build artifact across its chunk boundary");
	for (size_t i = 0; i < length; i++)
		check(bytes[i] == (i < CHUNK ? 'A' : 'a') + generation,
		      "verify the expected build artifact generation");
	free(bytes);
}

static void partition_artifact_churn(void)
{
	const char *published = ROOT "/work/artifact";
	const char *staged = ROOT "/work/artifact.tmp";
	unsigned char *data = malloc(CHUNK + 8);
	void *unreadable = mmap(NULL, 4096, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	int directory = open_file(ROOT "/work");
	int root = open_file(ROOT);
	int previous = -1;
	uint64_t written_before = io_metric(root, "write_bytes");
	uint64_t windows_before = io_metric(root, "write_windows");
	uint64_t slowest_file_sync = 0, slowest_publish = 0;
	uint64_t start = monotonic_ns();

	check(data && unreadable != MAP_FAILED, "allocate build artifact write buffers");
	for (unsigned int generation = 0; generation < PARTITION_ARTIFACT_GENERATIONS; generation++) {
		int fd = open(staged, O_CREAT | O_EXCL | O_RDWR, 0600);

		memset(data, 'A' + generation, CHUNK);
		memset(data + CHUNK, 'a' + generation, 8);
		uint64_t begin = monotonic_ns();
		check(fd >= 0, "open staged build artifact");
		if (!generation) {
			struct iovec pieces[] = {{data, CHUNK}, {unreadable, 8}};

			check(writev(fd, pieces, 2) == CHUNK && lseek(fd, 0, SEEK_CUR) == CHUNK &&
			      write(fd, data + CHUNK, 8) == 8,
			      "retry the tail after an indexed vectored write faults beyond its committed prefix");
		} else {
			check(write(fd, data, CHUNK + 8) == CHUNK + 8, "write the staged build artifact");
		}
		check(fsync(fd) == 0, "sync the staged build artifact");
		uint64_t synced = monotonic_ns();
		check(rename(staged, published) == 0 && fsync(directory) == 0,
		      "write and atomically publish a build artifact");
		uint64_t published_at = monotonic_ns();
		if (synced - begin > slowest_file_sync)
			slowest_file_sync = synced - begin;
		if (published_at - synced > slowest_publish)
			slowest_publish = published_at - synced;
		int current = open_file(published);

		verify_partition_artifact(current, generation);
		if (previous >= 0) {
			verify_partition_artifact(previous, generation - 1);
			close(previous);
		}
		previous = current;
		close(fd);
	}
	printf("VM: published and verified %u build artifact generations in %llu ms, "
	       "%zu logical bytes, %llu backing write bytes, %llu write windows, "
	       "max write+fsync %llu ns, max rename+directory fsync %llu ns\n",
	       PARTITION_ARTIFACT_GENERATIONS, (unsigned long long)((monotonic_ns() - start) / 1000000),
	       (size_t)PARTITION_ARTIFACT_GENERATIONS * (CHUNK + 8),
	       (unsigned long long)(io_metric(root, "write_bytes") - written_before),
	       (unsigned long long)(io_metric(root, "write_windows") - windows_before),
	       (unsigned long long)slowest_file_sync, (unsigned long long)slowest_publish);
	close(previous);
	close(root);
	close(directory);
	check(munmap(unreadable, 4096) == 0, "release faulting artifact write buffer");
	free(data);
}

static void verify_final_partition_artifact(void)
{
	int fd = open_file(ROOT "/work/artifact");
	struct stat st;

	verify_partition_artifact(fd, PARTITION_ARTIFACT_GENERATIONS - 1);
	check(fstat(fd, &st) == 0 && st.st_nlink == 1 &&
	      lstat(ROOT "/work/artifact.tmp", &st) < 0 && errno == ENOENT,
	      "only the final published artifact name survives");
	close(fd);
}

static void partition_file_commands(void)
{
	char *copy[] = {"/bin/cp", ROOT "/sample", ROOT "/work/copied", NULL};
	char *move[] = {"/bin/mv", "-f", ROOT "/work/copied", ROOT "/work/moved", NULL};
	char *archive[] = {"/bin/tar", "-cf", "/archive.tar", "-C", ROOT "/work", "moved", NULL};
	char *remove[] = {"/bin/rm", ROOT "/work/moved", NULL};
	char *extract[] = {"/bin/tar", "-xf", "/archive.tar",
			   "-C", ROOT "/work", NULL};

	struct stat source, destination, replaced;
	char old_bytes[3];
	int old_fd = open(ROOT "/work/moved", O_CREAT | O_EXCL | O_RDWR, 0600);

	check(old_fd >= 0 && write(old_fd, "old", 3) == 3 && fsync(old_fd) == 0,
	      "prepare an open destination for mv replacement");
	run_partition_command(copy);
	check(stat(ROOT "/work/copied", &source) == 0, "stat the source before mv");
	run_partition_command(move);
	check(stat(ROOT "/work/moved", &destination) == 0 &&
	      destination.st_ino == source.st_ino &&
	      access(ROOT "/work/copied", F_OK) < 0 && errno == ENOENT,
	      "mv transfers the source inode to the destination name");
	check(fstat(old_fd, &replaced) == 0 && !replaced.st_nlink &&
	      replaced.st_ino != destination.st_ino &&
	      pread(old_fd, old_bytes, sizeof(old_bytes), 0) == sizeof(old_bytes) &&
	      !memcmp(old_bytes, "old", sizeof(old_bytes)),
	      "mv leaves the old destination readable through its open descriptor");
	check(pwrite(old_fd, "new", sizeof(old_bytes), 0) == sizeof(old_bytes) &&
	      fsync(old_fd) == 0 &&
	      pread(old_fd, old_bytes, sizeof(old_bytes), 0) == sizeof(old_bytes) &&
	      !memcmp(old_bytes, "new", sizeof(old_bytes)),
	      "write and sync the replaced inode through its open descriptor");
	int new_fd = open_file(ROOT "/work/moved");

	check(pread(new_fd, old_bytes, sizeof(old_bytes), 0) == sizeof(old_bytes) &&
	      !memcmp(old_bytes, "III", sizeof(old_bytes)),
	      "writes to the replaced inode leave the named file intact");
	check(close(new_fd) == 0 && close(old_fd) == 0, "close both mv destination inodes");
	check(chown(ROOT "/work/moved", 1234, 2345) == 0, "set archive source ownership");
	pid_t child = fork();
	int status;

	check(child >= 0, "fork unprivileged file owner");
	if (!child) {
		if (setgid(2345) || setuid(1234))
			_exit(1);
		_exit(chown(ROOT "/work/moved", 5678, (gid_t)-1) < 0 && errno == EPERM ? 0 : 1);
	}
	check(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
	      WEXITSTATUS(status) == 0, "file owner cannot assign ownership to another user");
	struct timespec stamp[] = {{-42, 0}, {123456789, 0}};
	struct stat info;

	check(utimensat(AT_FDCWD, ROOT "/work/moved", stamp, 0) == 0 &&
	      stat(ROOT "/work/moved", &info) == 0 && info.st_atim.tv_sec == -42 &&
	      info.st_mtim.tv_sec == 123456789, "set indexed access and modification times");
	run_partition_command(archive);
	run_partition_command(remove);
	check(access(ROOT "/work/moved", F_OK) < 0 && errno == ENOENT,
	      "rm removed the copied file");
	run_partition_command(extract);

	char *install[] = {"/bin/install", "-m", "0750", ROOT "/work/moved",
			   ROOT "/work/link-target", NULL};
	char *link[] = {"/bin/ln", ROOT "/work/link-target", ROOT "/work/linked", NULL};
	char *chmod[] = {"/bin/chmod", "0770", ROOT "/work/linked", NULL};
	char *touch[] = {"/bin/touch", "-m", "-d", "@123456790",
			 ROOT "/work/linked", NULL};
	char *cleanup[] = {"/bin/rm", ROOT "/work/link-target", ROOT "/work/linked", NULL};

	run_partition_command(install);
	check(stat(ROOT "/work/link-target", &source) == 0 &&
	      source.st_size == CHUNK + 4 && (source.st_mode & 07777) == 0750,
	      "install copies the compressed source and sets its mode");
	run_partition_command(link);
	run_partition_command(chmod);
	run_partition_command(touch);
	check(stat(ROOT "/work/link-target", &source) == 0 &&
	      stat(ROOT "/work/linked", &destination) == 0 &&
	      source.st_ino == destination.st_ino && source.st_nlink == 2 &&
	      (source.st_mode & 07777) == 0770 && source.st_mtim.tv_sec == 123456790,
	      "ln shares the inode and chmod and touch update its metadata");
	new_fd = open_file(ROOT "/work/linked");
	char tail[4];

	check(pread(new_fd, tail, sizeof(tail), CHUNK) == sizeof(tail) &&
	      !memcmp(tail, "tail", sizeof(tail)) && close(new_fd) == 0,
	      "copied file retains the final chunk through the hard link");
	run_partition_command(cleanup);
}

static void verify_partition_shared_directory(bool writable)
{
	struct stat info;
	int status;

	check(stat(ROOT "/work/sticky", &info) == 0 &&
	      (info.st_mode & 07777) == 03777 && info.st_gid == 3456,
	      "indexed shared directory mode and group");
	if (writable) {
		pid_t child = fork();

		check(child >= 0, "fork a shared directory visitor");
		if (!child) {
			if (setgroups(0, NULL) || setgid(2345) || setuid(1234) ||
			    unlink(ROOT "/work/sticky/owned") == 0 || errno != EPERM ||
			    chown(ROOT "/work/sticky/owned", (uid_t)-1, (gid_t)-1))
				_exit(1);
			int fd = open(ROOT "/work/sticky/member", O_CREAT | O_EXCL | O_WRONLY, 01644);

			if (fd < 0 || close(fd) || mkdir(ROOT "/work/sticky/nested", 0755))
				_exit(1);
			if (mkdir(ROOT "/work/sticky/restricted", 0755) ||
			    chmod(ROOT "/work/sticky/restricted", 0755) ||
			    chmod(ROOT "/work/sticky/restricted", 02755))
				_exit(2);
			_exit(0);
		}
		check(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
		      WEXITSTATUS(status) == 0,
		      "sticky directory protects another owner's file and permits creation");
	}
	check(stat(ROOT "/work/sticky/member", &info) == 0 &&
	      info.st_uid == 1234 && info.st_gid == 3456 && (info.st_mode & 07777) == 01644,
	      "new regular file inherits the group and stores its sticky bit");
	check(stat(ROOT "/work/sticky/nested", &info) == 0 &&
	      info.st_uid == 1234 && info.st_gid == 3456 && (info.st_mode & S_ISGID),
	      "new subdirectory inherits the group and setgid bit");
	check(stat(ROOT "/work/sticky/restricted", &info) == 0 &&
	      info.st_uid == 1234 && info.st_gid == 3456 &&
	      (info.st_mode & 07777) == 0755,
	      "owner outside the directory group cannot restore setgid with chmod");
}

static void verify_partition_archive_file(void)
{
	unsigned char actual[4096], expected[4096];
	int fd = open_file(ROOT "/work/moved");
	int source = open_file("/tree/sample");
	struct stat info;
	ssize_t count;

	check(fstat(fd, &info) == 0 && info.st_uid == 1234 && info.st_gid == 2345,
	      "archive extraction preserved file ownership");
	check(info.st_mtim.tv_sec == 123456789 && !info.st_mtim.tv_nsec,
	      "archive extraction preserved modification time");

	do {
		count = read(source, expected, sizeof(expected));
		check(count >= 0 && read(fd, actual, sizeof(actual)) == count &&
		      !memcmp(actual, expected, (size_t)count),
		      "compare extracted file with the source");
	} while (count);
	close(source);
	close(fd);
}


static void verify_indexed_recompress_padding(int fd, const char *device)
{
	const size_t block = 4096;
	struct fiemap *map = calloc(1, sizeof(*map) + sizeof(struct fiemap_extent));
	void *physical = NULL;
	uint64_t stored = report_metric(fd, STATS_XATTR, "stored_bytes");
	int raw = open(device, O_RDONLY | O_DIRECT);

	check(raw >= 0 && map && posix_memalign(&physical, block, block) == 0,
	      "allocate aligned readback for indexed recompression padding");
	map->fm_length = CHUNK;
	map->fm_extent_count = 1;
	check(stored > 0 && stored < block && ioctl(fd, FS_IOC_FIEMAP, map) == 0 &&
	      map->fm_mapped_extents == 1 && (map->fm_extents[0].fe_flags & FIEMAP_EXTENT_ENCODED) &&
	      pread(raw, physical, block, map->fm_extents[0].fe_physical) == (ssize_t)block,
	      "read the recompressed payload block on NVMe");
	for (size_t i = stored; i < block; i++)
		check(((unsigned char *)physical)[i] == 0, "verify zero padding after the recompressed Zstd frame");
	check(close(raw) == 0, "close raw recompression readback");
	free(physical);
	free(map);
}

static void verify_indexed_cold_write(const char *device)
{
	unsigned char *data = malloc(CHUNK);
	struct stat before, after;
	struct statfs space;
	unsigned long long raw_free;
	int random = open_file("/dev/urandom");
	int filler = open(ROOT "/work/filler", O_CREAT | O_EXCL | O_WRONLY, 0644);
	int root = open_file(ROOT);
	int fd = open(ROOT "/work/cold", O_CREAT | O_EXCL | O_RDWR, 0644);

	check(data && fd >= 0 && filler >= 0, "prepare indexed cold-write fixture");
	check(fstatfs(root, &space) == 0, "measure free space before filling");
	/* A single inode leaf needs one page for the next checkpoint.
	 * Leave less than the former nine-page worst-case inode reservation.
	 */
	while (space.f_bavail > 74) {
		size_t bytes = (space.f_bavail - 74) * 4096;

		if (bytes > CHUNK)
			bytes = CHUNK;
		check(read(random, data, bytes) == (ssize_t)bytes &&
		      write(filler, data, bytes) == (ssize_t)bytes &&
		      fstatfs(root, &space) == 0, "fill the indexed volume to the reclaim threshold");
	}
	close(random);
	uint64_t filler_extents = report_metric(filler, STATS_XATTR, "raw_extents");
	uint64_t candidates = report_metric(root, STATS_XATTR, "recompress_candidates");
	uint64_t foreground_attempts = io_metric(root, "encode_attempts");
	unsigned long long simple_before = io_metric(root, "encode_simple_successes");
	close(filler);
	record_volume_sample("/cold.sqlite");
	check(mount(device, ROOT, "compressfs", MS_REMOUNT, "recompress=1") == 0,
	      "enable indexed cold recompression");
	memset(data, 'C', CHUNK);
	check(write(fd, data, CHUNK) == CHUNK && fsync(fd) == 0,
	      "write and sync hot indexed data");
	check(fstat(fd, &before) == 0 && before.st_blocks == CHUNK / 512 &&
	      report_metric(fd, STATS_XATTR, "raw_extents") == 1 &&
	      io_metric(root, "indexed_raw_deferrals") == 1 &&
	      io_metric(root, "indexed_raw_deferred_bytes") == CHUNK &&
	      report_metric(root, STATS_XATTR, "recompress_candidates") == candidates + 1,
	      "indexed hot write accounts for one committed raw deferral");
	verify_compression_attribute(fd, false);
	check(fstatfs(root, &space) == 0 && space.f_bavail <= 64,
	      "hot raw extent takes the volume below the background reclaim threshold");
	raw_free = space.f_bavail;
	int read_fd = open_file(ROOT "/work/cold");
	unsigned char *mapped = mmap(NULL, 4096, PROT_READ, MAP_SHARED, read_fd, 0);
	unsigned char resident;

	check(mapped != MAP_FAILED && close(read_fd) == 0 && mapped[0] == 'C' &&
	      mincore(mapped, 4096, &resident) == 0 && (resident & 1),
	      "cache a mapped page before indexed recompression");
	for (unsigned int attempt = 0; attempt < 15; attempt++) {
		check_window(fd, data, CHUNK, 0, 4096);
		usleep(100000);
	}
	check(!io_metric(root, "level10_commits") &&
	      report_metric(fd, STATS_XATTR, "raw_extents") == 1,
	      "demand reads postpone indexed recompression");
	check(close(fd) == 0 && mount(NULL, ROOT, "compressfs", MS_REMOUNT | MS_RDONLY, NULL) == 0,
	      "remount the indexed volume read-only with cold data queued");
	fd = open_file(ROOT "/work/cold");
	uint64_t suspended_runs = io_metric(root, "recompress_runs");
	uint64_t suspended_sequence = report_metric(root, STATS_XATTR, "sequence");

	usleep(1200000);
	check(io_metric(root, "recompress_runs") == suspended_runs &&
	      report_metric(root, STATS_XATTR, "sequence") == suspended_sequence &&
	      report_metric(fd, STATS_XATTR, "raw_extents") == 1,
	      "read-only remount suspends recompression without dropping the raw extent");
	check(mount(NULL, ROOT, "compressfs", MS_REMOUNT, NULL) == 0,
	      "resume writable indexed mount with cold recompression enabled");
	for (unsigned int attempt = 0; attempt < 100 && !io_metric(root, "level10_commits"); attempt++)
		usleep(100000);
	check(io_metric(root, "level10_commits") == 1 &&
	      report_metric(fd, STATS_XATTR, "zstd_extents") == 1 &&
	      fstat(fd, &after) == 0 && after.st_blocks == 8 &&
	      report_metric(root, STATS_XATTR, "recompress_candidates") == candidates &&
	      after.st_mtim.tv_sec == before.st_mtim.tv_sec &&
	      after.st_mtim.tv_nsec == before.st_mtim.tv_nsec &&
	      after.st_ctim.tv_sec == before.st_ctim.tv_sec &&
	      after.st_ctim.tv_nsec == before.st_ctim.tv_nsec,
	      "indexed cold recompression saves blocks and preserves inode timestamps");
	verify_compression_attribute(fd, true);
	check(mincore(mapped, 4096, &resident) == 0 && (resident & 1) &&
	      !memcmp(mapped, data, 4096) && munmap(mapped, 4096) == 0,
	      "cold recompression preserves the resident mapped data");
	check(posix_fadvise(fd, 0, CHUNK, POSIX_FADV_DONTNEED) == 0,
	      "evict cached data after indexed recompression");
	unsigned long long decodes = io_metric(root, "decode_attempts");

	check_window(fd, data, CHUNK, 0, 4096);
	check(io_metric(root, "decode_attempts") > decodes,
	      "fresh read decodes the replacement indexed extent");
	for (unsigned int attempt = 0; attempt < 100 && !io_metric(root, "recompress_reclaims"); attempt++)
		usleep(100000);
	check(io_metric(root, "recompress_reclaims") == 1 &&
	      fstatfs(root, &space) == 0 && space.f_bavail > raw_free &&
	      report_metric(root, STATS_XATTR, "retained_only_bytes") == 0,
	      "indexed background reclaim makes the saved blocks available");
	/* Let the worker scan the adjacent incompressible extents at both levels. */
	usleep(4400000);
	check(io_metric(root, "encode_attempts") <= foreground_attempts + 2 * filler_extents + 1,
	      "indexed worker bounds attempts on unchanged incompressible chunks");
	char *record[] = {"/cfsstat", "--record", "/cold.sqlite", ROOT, NULL};
	char *line = NULL;
	char simple_total[64];
	size_t line_capacity = 0;

	snprintf(simple_total, sizeof(simple_total), "\"encode_simple_successes\":\"%llu\"",
		 simple_before + 1);
	run_partition_command(record);
	export_stats("/cold.sqlite", "/cold.jsonl", false);
	FILE *history = fopen("/cold.jsonl", "r");

	check(history && getline(&line, &line_capacity, history) > 0 &&
	      getline(&line, &line_capacity, history) > 0 &&
	      strstr(line, "\"savings\":{\"payload_bytes\":\"") &&
	      strstr(line, "\"allocated_bps\":\"") &&
	      strstr(line, "\"indexed_raw_deferrals\":\"1\"") &&
	      strstr(line, "\"indexed_raw_deferred_bytes\":\"131072\"") &&
	      strstr(line, "\"recompress_foreground_deferrals\":\"") &&
	      strstr(line, "\"recompress_budget_yields\":\"") &&
	      strstr(line, "\"recompress_batch_yields\":\"") &&
	      strstr(line, "\"level10_commits\":\"1\"") &&
	      strstr(line, simple_total) &&
	      strstr(line, "\"recompress_reclaims\":\"1\""),
	      "indexed compression accounting survives SQLite export");
	fclose(history);
	check(io_metric(root, "recompress_runs") > 0 && io_metric(root, "recompress_run_ns") > 0,
	      "account completed recompression runs and their elapsed time");
	export_stats("/cold.sqlite", "/cold-delta.jsonl", true);
	history = fopen("/cold-delta.jsonl", "r");
	check(history && getline(&line, &line_capacity, history) > 0 &&
	      strstr(line, "\"io_delta\":{") && strstr(line, "\"level10_commits\":\"1\"") &&
	      strstr(line, "\"space_delta\":{\"logical_bytes\":\"131072\",\"mapped_bytes\":\"131072\"") &&
	      strstr(line, "\"indexed_raw_deferrals\":\"1\"") &&
	      strstr(line, "\"indexed_write_commits\":\"1\"") &&
	      strstr(line, "\"indexed_write_committed_bytes\":\"131072\"") &&
	      strstr(line, "\"backing_per_user_bps\":{") &&
	      strstr(line, "\"mean_operation_ns\":{") && strstr(line, "\"write_window\":\"") &&
	      strstr(line, "\"indexed_write\":\"") &&
	      strstr(line, "\"encode_simple_successes\":\"1\"") &&
	      strstr(line, "\"recompress_reclaims\":\"1\""),
	      "SQLite samples give exact cold recompression counter deltas");
	free(line);
	fclose(history);
	for (size_t offset = 0; offset < CHUNK; offset += 8192)
		check_window(fd, data, CHUNK, offset, 8192);
	check(mount(device, ROOT, "compressfs", MS_REMOUNT, "recompress=0") == 0,
	      "pause indexed cold recompression");
	verify_indexed_recompress_padding(fd, device);
	candidates = report_metric(root, STATS_XATTR, "recompress_candidates");
	random = open_file("/dev/urandom");
	int orphan = open(ROOT "/work/candidate", O_CREAT | O_EXCL | O_WRONLY, 0600);

	check(orphan >= 0 && read(random, data, 8192) == 8192 &&
	      write(orphan, data, 8192) == 8192 && fsync(orphan) == 0 &&
	      report_metric(root, STATS_XATTR, "recompress_candidates") == candidates + 1,
	      "add a temporary recompression candidate");
	check(rename(ROOT "/work/candidate", ROOT "/work/new-candidate") == 0 &&
	      report_metric(root, STATS_XATTR, "recompress_candidates") == candidates + 1,
	      "retain the recompression candidate after rename");
	check(link(ROOT "/work/new-candidate", ROOT "/work/candidate-alias") == 0 &&
	      unlink(ROOT "/work/new-candidate") == 0 &&
	      report_metric(root, STATS_XATTR, "recompress_candidates") == candidates + 1,
	      "retain the recompression candidate while a hard link remains");
	check(unlink(ROOT "/work/candidate-alias") == 0 &&
	      report_metric(root, STATS_XATTR, "recompress_candidates") == candidates &&
	      report_metric(root, STATS_XATTR, "orphan_allocated_bytes") >= 8192,
	      "exclude the open orphan from recompression candidates");
	int work = open_file(ROOT "/work");
	int temporary = openat(work, ".", O_TMPFILE | O_WRONLY, 0600);

	check(temporary >= 0 && write(temporary, data, 8192) == 8192 && fsync(temporary) == 0 &&
	      report_metric(root, STATS_XATTR, "recompress_candidates") == candidates,
	      "exclude an unpublished multi-block temporary file from recompression candidates");
	check(linkat(temporary, "", work, "tmp-candidate", AT_EMPTY_PATH) == 0 && fsync(work) == 0 &&
	      report_metric(root, STATS_XATTR, "recompress_candidates") == candidates + 1,
	      "add only the published temporary file's extents to recompression candidates");
	check(unlinkat(work, "tmp-candidate", 0) == 0 &&
	      report_metric(root, STATS_XATTR, "recompress_candidates") == candidates,
	      "remove only the unlinked temporary file's recompression candidates");
	close(temporary);
	close(work);
	close(orphan);
	close(random);
	close(fd);
	close(root);
	free(data);
}

static void trace_setting(const char *path, const char *value);

static void verify_indexed_pair_request(bool paired)
{
	/* The disposable partition starts at sector 2048. Its extent leaf
	 * precedes the first two payload blocks at partition byte 12288.
	 */
	const unsigned long long payload = 2048 + 12288 / 512;
	struct stat device;
	FILE *trace = fopen("/trace/trace", "r");
	size_t capacity = 0;
	char *line = NULL;
	unsigned int requests = 0, sectors = 0;

	check(trace && stat("/dev/nvme0n1", &device) == 0,
	      "open indexed NVMe block trace");
	while (getline(&line, &capacity, trace) > 0) {
		const char *event = strstr(line, "block_rq_issue:");
		unsigned int maj, min, count;
		unsigned long long start;
		char rw[16];

		if (!event || sscanf(event, "block_rq_issue: %u,%u %15s %*u () %llu + %u",
				     &maj, &min, rw, &start, &count) != 5 ||
		    makedev(maj, min) != device.st_rdev || rw[0] != 'R' ||
		    start < payload || start >= payload + 16)
			continue;
		requests++;
		sectors += count;
	}
	check(!ferror(trace) && fclose(trace) == 0, "read indexed NVMe block trace");
	free(line);
	printf("VM: indexed readahead pairs %s, %u payload request(s) for %u NVMe sectors\n",
	       paired ? "enabled" : "disabled", requests, sectors);
	check(requests == (paired ? 1 : 2) && sectors == 16,
	      "indexed NVMe requests match the readahead mode");
}

static void indexed_readahead_probe(const char *device, bool paired)
{
	int cache = open(device, O_RDONLY);
	unsigned char data[8];

	check(cache >= 0 && ioctl(cache, BLKFLSBUF, 0) == 0, "cold indexed partition backing cache");
	close(cache);
	check(mount(device, ROOT, "compressfs", MS_RDONLY,
		    paired ? "verify_allocations,pair_readahead" : "verify_allocations") == 0,
	      "mount indexed NVMe readahead fixture");
	int fd = open_file(ROOT "/sample");
	int root = open_file(ROOT);

	check(io_metric(root, "read_workspace_inits") == 0,
	      "indexed mount allocates no idle reader workspaces");
	trace_setting("/trace/tracing_on", "0");
	trace_setting("/trace/trace", "\n");
	trace_setting("/trace/tracing_on", "1");
	unsigned long long windows = io_metric(root, "read_windows");

	check(posix_fadvise(fd, CHUNK - 4096, 8192, POSIX_FADV_WILLNEED) == 0 &&
	      io_metric(root, "readahead_pairs") == (paired ? 1 : 0) &&
	      io_metric(root, "readahead_pair_bytes") == (paired ? 4100 : 0),
	      "indexed readahead honors the pair option");
	check(io_metric(root, "read_windows") - windows == (paired ? 3 : 4),
	      "paired readahead reuses one metadata read for both chunks");
	check(pread(fd, data, sizeof(data), CHUNK - 4) == sizeof(data) &&
	      !memcmp(data, "IIIItail", sizeof(data)), "read the indexed chunk boundary");
	check(io_metric(root, "read_workspace_inits") == 2 &&
	      io_metric(root, "decode_workspace_inits") == 1,
	      "two chunk slots initialize, with Zstd scratch only for the compressed one");
	check(pread(fd, data, sizeof(data), CHUNK - 4) == sizeof(data) &&
	      io_metric(root, "read_workspace_inits") == 2,
	      "repeat reads reuse initialized slots");
	trace_setting("/trace/tracing_on", "0");
	verify_indexed_pair_request(paired);
	int queued[2];
	off_t offset = CHUNK - 4;
	unsigned long long delivered = io_metric(root, "read_iter_bytes");

	check(pipe(queued) == 0 &&
	      splice(fd, &offset, queued[1], NULL, sizeof(data), 0) == sizeof(data) &&
	      offset == CHUNK + 4 &&
	      read(queued[0], data, sizeof(data)) == sizeof(data) &&
	      !memcmp(data, "IIIItail", sizeof(data)) &&
	      io_metric(root, "read_iter_bytes") - delivered == sizeof(data),
	      "read-only indexed splice accounts for bytes queued to the pipe");
	close(queued[0]);
	close(queued[1]);
	close(root);
	close(fd);
	check(umount(ROOT) == 0, "unmount indexed readahead fixture");
}

static void verify_indexed_punched_file(void)
{
	unsigned char bytes[8];
	struct stat info;
	int fd = open_file(ROOT "/work/punched");

	check(fstat(fd, &info) == 0 && info.st_size == 2 * CHUNK + 8 &&
	      info.st_blocks == 8 && lseek(fd, 0, SEEK_HOLE) == CHUNK - 4 &&
	      lseek(fd, CHUNK, SEEK_DATA) < 0 && errno == ENXIO &&
	      pread(fd, bytes, sizeof(bytes), CHUNK - 8) == sizeof(bytes) &&
	      !memcmp(bytes, "AAAA\0\0\0\0", sizeof(bytes)),
	      "indexed hole punch keeps the prefix and zero-fills the punched range");
	close(fd);
}

static void punch_indexed_fixture(void)
{
	unsigned char *data = malloc(CHUNK);
	unsigned char edge[8];
	int fd = open(ROOT "/work/punched", O_CREAT | O_EXCL | O_RDWR, 0644);

	check(data && fd >= 0, "create indexed hole-punch fixture");
	memset(data, 'A', CHUNK);
	check(write(fd, data, CHUNK) == CHUNK, "write indexed punch prefix");
	memset(data, 'B', CHUNK);
	check(write(fd, data, CHUNK) == CHUNK && write(fd, "last", 4) == 4 &&
	      ftruncate(fd, 2 * CHUNK + 8) == 0,
	      "write indexed punch range and short tail");
	int read_fd = open_file(ROOT "/work/punched");
	unsigned char *prefix = mmap(NULL, 4096, PROT_READ, MAP_SHARED, read_fd, 0);
	unsigned char resident;

	check(prefix != MAP_FAILED && close(read_fd) == 0, "map the unaffected indexed prefix");
	check(prefix[0] == 'A' && mincore(prefix, 4096, &resident) == 0 && (resident & 1),
	      "cache the first indexed page outside the punch range");
	check(pread(fd, edge, sizeof(edge), CHUNK - 8) == sizeof(edge),
	      "cache the indexed punch boundary before replacement");
	check(fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, CHUNK - 4, CHUNK + 6) == 0 &&
	      lseek(fd, 0, SEEK_HOLE) == CHUNK - 4 &&
	      lseek(fd, CHUNK, SEEK_DATA) == 2 * CHUNK &&
	      pread(fd, edge, sizeof(edge), CHUNK - 8) == sizeof(edge) &&
	      !memcmp(edge, "AAAA\0\0\0\0", sizeof(edge)) &&
	      pread(fd, edge, 4, 2 * CHUNK) == 4 && !memcmp(edge, "\0\0st", 4),
	      "indexed byte-range punch preserves bytes beyond both boundaries");
	check(mincore(prefix, 4096, &resident) == 0 && (resident & 1) &&
	      prefix[0] == 'A' && munmap(prefix, 4096) == 0,
	      "indexed hole punch retains the cached page outside the affected range");
	check(fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 4, 4) == 0 &&
	      pread(fd, edge, sizeof(edge), 0) == sizeof(edge) &&
	      !memcmp(edge, "AAAA\0\0\0\0", sizeof(edge)),
	      "indexed punch within one chunk zeros only the requested bytes");
	int root = open_file(ROOT);
	unsigned long long sequence = report_metric(root, STATS_XATTR, "sequence");

	check(fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 2 * CHUNK + 8, CHUNK) == 0 &&
	      report_metric(root, STATS_XATTR, "sequence") == sequence,
	      "indexed punch beyond EOF succeeds without publishing a checkpoint");
	close(root);
	check(fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 2 * CHUNK, CHUNK) == 0 &&
	      fsync(fd) == 0, "indexed punch spanning EOF removes the covered short extent");
	close(fd);
	free(data);
	verify_indexed_punched_file();
	verify_partition_short_write_data();
}

static void verify_indexed_symlink(void)
{
	struct stat link_info, file_info;
	char target[12];
	unsigned char bytes[4];
	const char *path = ROOT "/inside/sym";
	int fd;

	check(lstat(path, &link_info) == 0 && S_ISLNK(link_info.st_mode) &&
	      link_info.st_size == 9 && readlink(path, target, sizeof(target)) == 9 &&
	      !memcmp(target, "../sample", 9), "read imported relative NVMe symlink");
	check(stat(path, &link_info) == 0 && stat(ROOT "/sample", &file_info) == 0 &&
	      link_info.st_ino == file_info.st_ino, "follow imported NVMe symlink");
	fd = open_file(path);
	check(pread(fd, bytes, sizeof(bytes), CHUNK - 4) == sizeof(bytes) &&
	      !memcmp(bytes, "IIII", sizeof(bytes)), "read compressed file through NVMe symlink");
	close(fd);
}

static void verify_live_indexed_symlink(void)
{
	char target[16];
	struct stat info, sample;

	check(lstat(ROOT "/work/live-symlink", &info) == 0 &&
	      S_ISLNK(info.st_mode) && info.st_size == 9 &&
	      readlink(ROOT "/work/live-symlink", target, sizeof(target)) == 9 &&
	      !memcmp(target, "../sample", 9) &&
	      stat(ROOT "/work/live-symlink", &info) == 0 &&
	      stat(ROOT "/sample", &sample) == 0 && info.st_ino == sample.st_ino,
	      "resolve the live relative symbolic link");
}

static const struct timespec indexed_symlink_times[] = {
	{ .tv_sec = 1234567890, .tv_nsec = 123456789 },
	{ .tv_sec = 1234567891, .tv_nsec = 987654321 },
};

static void verify_indexed_symlink_metadata(void)
{
	struct stat link, target, source;

	check(lstat(ROOT "/work/live-symlink", &link) == 0 &&
	      S_ISLNK(link.st_mode) && (link.st_mode & 0777) == 0777 &&
	      link.st_uid == 1234 && link.st_gid == 2345 &&
	      link.st_atim.tv_sec == indexed_symlink_times[0].tv_sec &&
	      link.st_atim.tv_nsec == indexed_symlink_times[0].tv_nsec &&
	      link.st_mtim.tv_sec == indexed_symlink_times[1].tv_sec &&
	      link.st_mtim.tv_nsec == indexed_symlink_times[1].tv_nsec &&
	      stat(ROOT "/work/live-symlink", &target) == 0 && stat("/tree/sample", &source) == 0 &&
	      target.st_uid == source.st_uid && target.st_gid == source.st_gid &&
	      target.st_mtim.tv_sec != indexed_symlink_times[1].tv_sec,
	      "preserve symlink ownership and nanosecond times without modifying the referent");
}

static void create_live_indexed_symlink(void)
{
	char *copy[] = {"/bin/cp", "-a", ROOT "/work/original-symlink",
			ROOT "/work/copied-symlink", NULL};
	char *archive[] = {"/bin/tar", "-cf", "/symlink.tar", "-C", ROOT "/work",
			   "live-symlink", NULL};
	char *extract[] = {"/bin/tar", "-xf", "/symlink.tar", "-C", ROOT "/work", NULL};
	char target[16];

	check(symlink("../sample", ROOT "/work/original-symlink") == 0,
	      "create live symbolic link");
	run_partition_command(copy);
	check(link(ROOT "/work/copied-symlink", ROOT "/work/alias-symlink") == 0 &&
	      rename(ROOT "/work/alias-symlink", ROOT "/work/live-symlink") == 0 &&
	      unlink(ROOT "/work/copied-symlink") == 0 &&
	      unlink(ROOT "/work/original-symlink") == 0,
	      "copy, hard-link, rename, and unlink live symbolic links");
	check(symlink("missing", ROOT "/work/dangling-symlink") == 0 &&
	      readlink(ROOT "/work/dangling-symlink", target, sizeof(target)) == 7 &&
	      !memcmp(target, "missing", 7) &&
	      access(ROOT "/work/dangling-symlink", F_OK) < 0 && errno == ENOENT &&
	      unlink(ROOT "/work/dangling-symlink") == 0, "handle a dangling symbolic link");
	run_partition_command(archive);
	check(unlink(ROOT "/work/live-symlink") == 0, "remove the archived symlink");
	run_partition_command(extract);
	verify_live_indexed_symlink();
	check(lchown(ROOT "/work/live-symlink", 1234, 2345) == 0 &&
	      utimensat(AT_FDCWD, ROOT "/work/live-symlink", indexed_symlink_times,
			AT_SYMLINK_NOFOLLOW) == 0,
	      "update metadata on the symbolic link itself");
	verify_indexed_symlink_metadata();
}

static void verify_published_tmpfile(void)
{
	char body[10];
	struct stat info;
	int fd = open_file(ROOT "/work/tmp-published");

	check(fstat(fd, &info) == 0 && info.st_nlink == 1 && info.st_size == sizeof(body) &&
	      pread(fd, body, sizeof(body), 0) == sizeof(body) &&
	      !memcmp(body, "temp bytes", sizeof(body)), "read the published O_TMPFILE");
	close(fd);
}

static void verify_indexed_tmpfile(void)
{
	int dir = open_file(ROOT "/work");
	int root = open_file(ROOT);
	struct stat before, after;
	char byte;

	for (int attempt = 0; attempt < 100 && report_metric(root, STATS_XATTR, "orphan_inodes"); attempt++)
		usleep(20000);
	check(!report_metric(root, STATS_XATTR, "orphan_inodes") && fstat(dir, &before) == 0,
	      "start O_TMPFILE test with no outstanding orphans");
	int fd = openat(dir, ".", O_TMPFILE | O_RDWR, 0600);
	int discard = openat(dir, ".", O_TMPFILE | O_EXCL | O_RDWR, 0600);

	check(fd >= 0 && discard >= 0 &&
	      fstat(fd, &after) == 0 && after.st_nlink == 0 &&
	      fstat(dir, &after) == 0 && after.st_mtim.tv_sec == before.st_mtim.tv_sec &&
	      after.st_mtim.tv_nsec == before.st_mtim.tv_nsec,
	      "create unnamed inodes without changing directory modification time");
	check(write(fd, "temp bytes", 10) == 10 && fsync(fd) == 0 &&
	      write(discard, "discard", 7) == 7 && fsync(discard) == 0 &&
	      report_metric(root, STATS_XATTR, "orphan_inodes") == 2,
	      "sync data while both temporary inodes are still unnamed");
	check(linkat(discard, "", dir, "tmp-discard", AT_EMPTY_PATH) < 0 && errno == ENOENT &&
	      close(discard) == 0, "O_EXCL prevents publishing an unnamed file");
	for (int attempt = 0; attempt < 100 && report_metric(root, STATS_XATTR, "orphan_inodes") != 1; attempt++)
		usleep(20000);
	check(report_metric(root, STATS_XATTR, "orphan_inodes") == 1 &&
	      pread(fd, &byte, 1, 0) == 1 && byte == 't',
	      "retire the closed temporary inode while retaining the open one");
	check(linkat(fd, "", dir, "tmp-published", AT_EMPTY_PATH) == 0 &&
	      fsync(dir) == 0 && close(fd) == 0 &&
	      !report_metric(root, STATS_XATTR, "orphan_inodes"),
	      "publish the remaining temporary inode and sync its directory");
	close(root);
	close(dir);
	verify_published_tmpfile();
}

static void indexed_foreground_latency(const char *device);

static void verify_indexed_mount_lifecycle(void)
{
	const char *old = ROOT "/work/freeze-source";
	const char *new = ROOT "/work/freeze-target";
	int dir = open_file(ROOT "/work");
	int fd = open(old, O_WRONLY | O_CREAT | O_EXCL, 0600);
	int ready[2], done[2], status;
	char byte;

	check(fd >= 0 && write(fd, "F", 1) == 1 && close(fd) == 0,
	      "create the indexed freeze fixture");
	check(pipe(ready) == 0 && pipe(done) == 0, "create freeze coordination pipes");
	check(ioctl(dir, FIFREEZE, 0) == 0, "freeze the writable NVMe partition");
	pid_t child = fork();

	check(child >= 0, "fork indexed namespace writer");
	if (!child) {
		close(ready[0]);
		close(done[0]);
		check(write(ready[1], "R", 1) == 1 && rename(old, new) == 0 &&
		      fsync(dir) == 0 && write(done[1], "D", 1) == 1,
		      "rename and sync after thaw");
		_exit(0);
	}
	close(ready[1]);
	close(done[1]);
	check(read(ready[0], &byte, 1) == 1 && byte == 'R', "wait for the indexed writer");
	close(ready[0]);
	struct pollfd completion = { .fd = done[0], .events = POLLIN };

	check(poll(&completion, 1, 100) == 0 && access(old, F_OK) == 0 &&
	      access(new, F_OK) < 0 && errno == ENOENT, "freeze blocks namespace publication");
	check(ioctl(dir, FITHAW, 0) == 0, "thaw the NVMe partition");
	check(poll(&completion, 1, 5000) == 1 && read(done[0], &byte, 1) == 1 && byte == 'D' &&
	      waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0,
	      "thaw releases the namespace writer");
	close(done[0]);
	fd = open_file(new);
	check(read(fd, &byte, 1) == 1 && byte == 'F', "verify the thawed indexed file");
	int root = open_file(ROOT);
	uint64_t mount_hi = io_metric(root, "mount_id_hi");
	uint64_t mount_lo = io_metric(root, "mount_id_lo");
	uint64_t sequence = report_metric(fd, STATS_XATTR, "sequence");

	check(mount(NULL, ROOT, "compressfs", MS_REMOUNT | MS_RDONLY, NULL) == 0 &&
	      open(new, O_WRONLY) < 0 && errno == EROFS &&
	      pread(fd, &byte, 1, 0) == 1 && byte == 'F' &&
	      report_metric(fd, STATS_XATTR, "sequence") == sequence,
	      "read-only remount rejects writes and preserves the committed view");
	check(mount(NULL, ROOT, "compressfs", MS_REMOUNT, NULL) == 0 &&
	      io_metric(root, "mount_id_hi") == mount_hi &&
	      io_metric(root, "mount_id_lo") == mount_lo, "resume the same writable mount");
	int writer = open(new, O_WRONLY);

	check(writer >= 0 && pwrite(writer, "W", 1, 0) == 1 && fsync(writer) == 0 &&
	      close(writer) == 0 && pread(fd, &byte, 1, 0) == 1 && byte == 'W' &&
	      report_metric(fd, STATS_XATTR, "sequence") == sequence + 1,
	      "writes resume and an existing reader sees the new checkpoint");
	check(close(root) == 0 && close(fd) == 0 && unlink(new) == 0 &&
	      fsync(dir) == 0 && close(dir) == 0, "retire the indexed lifecycle fixture");
}

struct partition_trim_stats {
	unsigned long long write_sectors;
	unsigned long long discard_requests;
	unsigned long long discard_sectors;
};

static struct partition_trim_stats read_partition_trim_stats(int fd)
{
	struct stat device;
	char path[80];
	unsigned long long fields[14];

	check(fstat(fd, &device) == 0 && S_ISBLK(device.st_mode),
	      "identify the trim test partition");
	snprintf(path, sizeof(path), "/sys/dev/block/%u:%u/stat",
		 major(device.st_rdev), minor(device.st_rdev));
	FILE *stats = fopen(path, "r");

	check(stats != NULL, "open partition block statistics");
	for (size_t i = 0; i < sizeof(fields) / sizeof(fields[0]); i++)
		check(fscanf(stats, "%llu", &fields[i]) == 1, "read partition block statistics");
	check(fclose(stats) == 0, "close partition block statistics");
	return (struct partition_trim_stats){ fields[6], fields[11], fields[13] };
}

static void mount_indexed_partition_from_fstab(const char *device)
{
	static const char entry[] =
		"PARTUUID=53c0f501-01 " ROOT " compressfs defaults 0 2\n";
	char *check_cmd[] = {"/bin/fsck", "-A", "-T", "--", "-a", "-f", NULL};
	char *mount_cmd[] = {"/bin/mount", "-T", "/fstab", ROOT, NULL};
	char *mount_ro[] = {"/bin/mount", "-T", "/fstab", "-o", "ro,verify_allocations", ROOT, NULL};
	struct statfs space;
	struct stat source, mounted;
	int fstab = open("/fstab", O_WRONLY | O_CREAT | O_EXCL, 0600);

	check(fstab >= 0 && write(fstab, entry, sizeof(entry) - 1) == sizeof(entry) - 1 &&
	      close(fstab) == 0, "write the indexed partition fstab fixture");
	check(mkdir("/proc", 0755) == 0 && mount("proc", "/proc", "proc", 0, NULL) == 0,
	      "mount procfs for fstab partition lookup");
	check(mount("sysfs", "/sys", "sysfs", 0, NULL) == 0,
	      "mount sysfs for fstab partition lookup");
	check(setenv("FSTAB_FILE", "/fstab", 1) == 0 &&
	      setenv("PATH", "/sbin:/bin", 1) == 0, "configure the fsck dispatcher");
	run_partition_command(check_cmd);
	run_partition_command(mount_cmd);
	check(stat(device, &source) == 0 && stat(ROOT, &mounted) == 0 &&
	      mounted.st_dev == source.st_rdev &&
	      statfs(ROOT, &space) == 0 && !(space.f_flags & ST_RDONLY) && space.f_bavail,
	      "fstab mounts the indexed partition writable by PARTUUID");
	expect_partition_command(check_cmd, 8);
	check(umount(ROOT) == 0, "unmount the fstab writable mount");
	run_partition_command(mount_ro);
	check(statfs(ROOT, &space) == 0 && (space.f_flags & ST_RDONLY),
	      "fstab mount accepts an explicit read-only override");
	check(unsetenv("FSTAB_FILE") == 0, "restore the default fstab path");
	check(umount("/sys") == 0 && umount("/proc") == 0 &&
	      rmdir("/proc") == 0,
	      "release fstab lookup mounts");
}

static void set_nvme_fixture_partition_size(long long length)
{
	struct blkpg_partition partition = {
		.start = 1024 * 1024,
		.length = length,
		.pno = 1,
	};
	struct blkpg_ioctl_arg resize = {
		.op = BLKPG_RESIZE_PARTITION,
		.datalen = sizeof(partition),
		.data = &partition,
	};
	int disk = open_file("/dev/nvme0n1");

	check(ioctl(disk, BLKPG, &resize) == 0 && close(disk) == 0,
	      "resize the guest's disposable partition mapping");
}

static void verify_accounting_series_unmount(const char *device, bool reopen)
{
	const char *database = reopen ? "/series-remount.sqlite" : "/series-unmount.sqlite";
	const char *output = reopen ? "/series-remount.jsonl" : "/series-unmount.jsonl";
	pid_t child = fork();
	int status;

	check(child >= 0, "fork series recorder before unmount");
	if (child == 0) {
		execl("/cfsstat", "cfsstat", "--record-series", database, ROOT, "2", "2000", NULL);
		_exit(127);
	}
	/* Database creation follows release of the sample's mount descriptor. */
	for (unsigned int attempt = 0; attempt < 200 && access(database, F_OK) < 0; attempt++)
		usleep(10000);
	check(access(database, F_OK) == 0, "wait for the first series sample to open its database");
	check(umount(ROOT) == 0, "unmount between accounting captures");
	if (reopen)
		check(mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
		      "mount the same indexed volume again before the second capture");
	check(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
	      WEXITSTATUS(status) == 1, "the next accounting capture rejects a missing or replaced mount");
	if (reopen)
		check(umount(ROOT) == 0, "unmount the replacement after the accounting series");

	export_stats(database, output, false);
	FILE *history = fopen(output, "r");
	char *row = NULL;
	size_t capacity = 0;

	check(history && getline(&row, &capacity, history) > 0 &&
	      strstr(row, "volume_uuid_hi") && strstr(row, "mount_id_hi"),
	      "first series sample survives unmount");
	check(getline(&row, &capacity, history) < 0 && feof(history) && fclose(history) == 0,
	      "failed capture leaves exactly one persisted series sample");
	free(row);
}

enum { TRIM_RACE_SAMPLES = 16 };

static void verify_trim_with_writes(int root, int fd);

static void partition_indexed_trim_race(const char *device)
{
	const char *path = ROOT "/work/trim-race";
	unsigned char expected[4096];
	int root = open_file(ROOT);
	int fd = open(path, O_CREAT | O_EXCL | O_RDWR, 0600);

	check(fd >= 0, "create the indexed trim-race file");
	verify_trim_with_writes(root, fd);
	check(close(fd) == 0 && close(root) == 0 && umount(ROOT) == 0,
	      "unmount after concurrent indexed writes and discard");
	expect_offline_check(device, "-n", NULL, 0);
	check(mount(device, ROOT, "compressfs", 0, "pair_readahead") == 0,
	      "remount the indexed trim-race file");
	fd = open_file(path);
	memset(expected, 'a' + TRIM_RACE_SAMPLES - 1, sizeof(expected));
	check_window(fd, expected, sizeof(expected), 0, sizeof(expected));
	check(close(fd) == 0 && unlink(path) == 0, "remove the checked indexed trim-race file");
}

static void indexed_format_device(bool recovered, bool repair_in_place)
{
	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "indexed format devtmpfs");
	probe_device();
	const char *device = "/dev/nvme0n1p1";
	const char *expected_sector = getenv("compressfs_nvme_sector");
	int partition = open_file(device);
	int sector = 0;

	check(expected_sector && ioctl(partition, BLKSSZGET, &sector) == 0 &&
	      sector == atoi(expected_sector) && close(partition) == 0,
	      "confirm the NVMe partition logical sector size");
	printf("VM: indexed NVMe partition uses %d-byte logical sectors\n", sector);

	if (recovered) {
		if (repair_in_place)
			expect_offline_check(device, "--repair-in-place", NULL, 1);
		check(mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
		      "mount recovered indexed partition");
		expect_offline_check(device, "--repair-in-place", NULL, 8);
		verify_indexed_partition_file(0600);
		verify_indexed_symlink();
		verify_live_indexed_symlink();
		verify_indexed_symlink_metadata();
		verify_published_tmpfile();
		struct stat root, tree;
		check(stat(ROOT, &root) == 0 && root.st_mtim.tv_sec > 0 &&
		      stat("/tree", &tree) == 0 &&
		      (root.st_mode & 0777) == (tree.st_mode & 0777),
		      "recovery restores the earlier root permissions");
		verify_partition_archive_file();
		verify_final_partition_artifact();
		if (access("/opt/lean/bin/lean", X_OK) == 0) {
			uint32_t recovered_sums[3];
			char actual[27];
			const char *reference = getenv("compressfs_lean_reference_crc");

			lean_output_checksums(ROOT "/work/lean", recovered_sums);
			snprintf(actual, sizeof(actual), "%08x,%08x,%08x",
				 recovered_sums[0], recovered_sums[1], recovered_sums[2]);
			check(reference && !strcmp(actual, reference), "all repaired Lean outputs match the reference CRCs");
			consume_partition_lean();
		}
		verify_partition_sparse_file();
		verify_partition_boundary_times();
		verify_partition_shared_directory(false);
		check(stat(ROOT "/inside", &tree) == 0 && (tree.st_mode & 07777) == 03777,
		      "recovery preserves the imported sticky directory");
		verify_indexed_punched_file();
		int cold = open_file(ROOT "/work/cold");
		unsigned char expected[8192];
		memset(expected, 'C', sizeof(expected));
		check(report_metric(cold, STATS_XATTR, "zstd_extents") == 1,
		      "recovery preserves the compressed indexed extent");
		for (size_t offset = 0; offset < CHUNK; offset += sizeof(expected)) {
			unsigned char actual[8192];
			check(pread(cold, actual, sizeof(actual), offset) == sizeof(actual) &&
			      !memcmp(actual, expected, sizeof(actual)), "verify recovered cold data");
		}
		close(cold);
		check(access(ROOT "/temporary", F_OK) < 0 && errno == ENOENT,
		      "recovery preserves the earlier unlink");
		check(umount(ROOT) == 0, "unmount recovered indexed partition");
		puts("COMPRESSFS_INDEXED_PARTITION_RECOVERY_PASS");
		return;
	}

	check(chmod("/tree/inside", 03777) == 0 &&
	      link("/tree/sample", "/tree/inside/alias") == 0 &&
	      symlink("../sample", "/tree/inside/sym") == 0,
	      "prepare an imported sticky directory with a hard link");
	struct timespec imported_file_time[] = {{0, UTIME_OMIT}, {-2, 123456789}};
	struct timespec imported_dir_time[] = {{0, UTIME_OMIT}, {5678, 987654321}};

	check(utimensat(AT_FDCWD, "/tree/sample", imported_file_time, 0) == 0 &&
	      utimensat(AT_FDCWD, "/tree/inside", imported_dir_time, 0) == 0,
	      "set source modification times before NVMe format");
	set_nvme_fixture_partition_size(768 * 1024);
	expect_format_device_at(device, "--indexed", "/tree", "--preserve-mtime", "--extended-format", 0);
	set_nvme_fixture_partition_size(1024 * 1024);
	check(mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "mount the original filesystem on the expanded partition");
	int before_grow = open_file(ROOT);

	check(report_metric(before_grow, STATS_XATTR, "filesystem_bytes") == 768 * 1024 &&
	      report_metric(before_grow, STATS_XATTR, "backing_device_bytes") == 1024 * 1024 &&
	      report_metric(before_grow, STATS_XATTR, "growable_bytes") == 256 * 1024,
	      "report the space available after NVMe partition expansion");
	expect_device_maintenance_format(device, "grow", "--indexed", NULL, 1);
	check(close(before_grow) == 0 && umount(ROOT) == 0, "unmount before growing");
	expect_device_maintenance_format(device, "grow", "--indexed", NULL, 0);
	expect_offline_check(device, "-n", NULL, 0);
	set_nvme_fixture_partition_size(768 * 1024);
	expect_offline_check(device, "--repair-in-place", NULL, 4);
	set_nvme_fixture_partition_size(1024 * 1024);
	expect_offline_check(device, "-n", NULL, 0);
	expect_format_device_at(device, "--indexed", "/tree", NULL, NULL, 1);
	check(mkdir("/trace", 0700) == 0 && mount("tracefs", "/trace", "tracefs", 0, NULL) == 0,
	      "mount indexed NVMe tracefs");
	trace_setting("/trace/tracing_on", "0");
	trace_setting("/trace/events/block/block_rq_issue/enable", "1");
	indexed_readahead_probe(device, false);
	indexed_readahead_probe(device, true);
	trace_setting("/trace/events/block/block_rq_issue/enable", "0");
	check(umount("/trace") == 0, "unmount indexed NVMe tracefs");
	check(syscall(SYS_delete_module, "compressfs", O_NONBLOCK) == 0,
	      "unload the module before testing fstab autoload");
	mount_indexed_partition_from_fstab(device);
	verify_indexed_symlink();
	struct statfs space;
	check(statfs(ROOT, &space) == 0 && space.f_blocks == 256 && !space.f_bavail,
	      "indexed filesystem uses the expanded partition capacity after offline growth");
	int fd = open_file(ROOT "/sample");
	unsigned char data[8];
	struct stat source, alias, imported;
	check(stat(ROOT "/inside", &imported) == 0 && (imported.st_mode & 07777) == 03777,
	      "indexed direct formatter preserves the source directory sticky and setgid bits");
	check(imported.st_mtim.tv_sec == 5678 && imported.st_mtim.tv_nsec == 987654321,
	      "indexed direct formatter preserves directory modification time");
	check(fstat(fd, &source) == 0 && stat(ROOT "/inside/alias", &alias) == 0 &&
	      source.st_ino == alias.st_ino && source.st_nlink == 2,
	      "indexed direct formatter preserves imported hard links");
	check(source.st_mtim.tv_sec == -2 && source.st_mtim.tv_nsec == 123456789 &&
	      alias.st_mtim.tv_sec == -2 && alias.st_mtim.tv_nsec == 123456789,
	      "indexed direct formatter preserves the hard-linked file modification time");
	close(fd);
	fd = open_file(ROOT "/inside/sample");
	check(pread(fd, data, sizeof(data), 0) == 6 && !memcmp(data, "nested", 6),
	      "read indexed nested source from NVMe");
	close(fd);
	expect_format_device_at(device, "--indexed", "/tree", NULL, NULL, 1);
	expect_device_maintenance_format(device, "trim-device", "--indexed", "--force", 1);
	expect_device_maintenance_format(device, "reclaim", "--indexed", NULL, 1);
	check(mount(NULL, ROOT, "compressfs", MS_REMOUNT, NULL) < 0 && errno == EROFS &&
	      open(ROOT "/sample", O_WRONLY) < 0 && errno == EROFS &&
	      statfs(ROOT, &space) == 0 && !space.f_bavail,
	      "an initially read-only mount stays read-only after a rejected upgrade");
	check(umount(ROOT) == 0, "unmount indexed NVMe partition");
	check(mount(device, ROOT, "compressfs", 0, "pair_readahead") == 0,
	      "mount the NVMe partition writable with paired readahead");
	int root_fd = open_file(ROOT);
	struct fstrim_range protected = { .start = 0, .len = 12288 };
	struct fstrim_range stale = { .start = 255 * 4096, .len = 4096 };
	void *aligned = NULL;
	int raw = open(device, O_RDONLY | O_DIRECT);

	check(raw >= 0 && posix_memalign(&aligned, 4096, 4096) == 0 &&
	      pread(raw, aligned, 4096, stale.start) == 4096 &&
	      !memcmp(aligned, "stale", 5), "read stale indexed free block before FITRIM");
	check(ioctl(root_fd, FITRIM, &protected) == 0 && !protected.len,
	      "indexed FITRIM skips checkpoint and live metadata");
	if (getenv("compressfs_indexed_trim_fault")) {
		check(ioctl(root_fd, FITRIM, &stale) < 0 && (errno == EIO || errno == ENODATA) &&
		      io_metric(root_fd, "discard_errors") == 1 &&
		      !io_metric(root_fd, "discard_bytes") &&
		      !report_metric(root_fd, STATS_XATTR, "frozen") &&
		      pread(raw, aligned, 4096, stale.start) == 4096 &&
		      !memcmp(aligned, "stale", 5),
		      "failed indexed discard leaves data and the checkpoint intact");
		free(aligned);
		close(raw);
		int probe = open(ROOT "/trim-fault", O_CREAT | O_EXCL | O_WRONLY, 0600);

		check(probe >= 0 && write(probe, "safe", 4) == 4 && fsync(probe) == 0 &&
		      close(probe) == 0 && close(root_fd) == 0 && umount(ROOT) == 0,
		      "publish and sync a new file after failed discard");
		check(mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
		      "remount the indexed volume after a discard failure");
		probe = open_file(ROOT "/trim-fault");
		check_window(probe, (const unsigned char *)"safe", 4, 0, 4);
		check(close(probe) == 0 && umount(ROOT) == 0, "unmount after checking the post-discard write");
		puts("COMPRESSFS_INDEXED_TRIM_FAULT_PASS");
		return;
	}
	record_volume_sample("/trim-history.sqlite");
	check(mount("sysfs", "/sys", "sysfs", 0, NULL) == 0,
	      "mount sysfs for partition discard accounting");
	struct partition_trim_stats before_trim = read_partition_trim_stats(raw);

	check(ioctl(root_fd, FITRIM, &stale) == 0 && stale.len == 4096 &&
	      io_metric(root_fd, "discard_bytes") == 4096 &&
	      pread(raw, aligned, 4096, stale.start) == 4096 &&
	      !memcmp(aligned, "\0\0\0\0\0", 5),
	      "indexed FITRIM discards the selected free block");
	struct partition_trim_stats after_trim = read_partition_trim_stats(raw);

	check(after_trim.write_sectors == before_trim.write_sectors &&
	      after_trim.discard_requests > before_trim.discard_requests &&
	      after_trim.discard_sectors >= before_trim.discard_sectors &&
	      after_trim.discard_sectors - before_trim.discard_sectors == stale.len / 512,
	      "partition block statistics agree with indexed FITRIM bytes");
	check(umount("/sys") == 0, "unmount sysfs after sampling partition discard");
	record_volume_sample("/trim-history.sqlite");
	export_stats_range("/trim-history.sqlite", "/trim-delta.json", "1", "2");
	{
		char expected[96];
		char *row = NULL;
		size_t capacity = 0;
		FILE *report = fopen("/trim-delta.json", "r");
		unsigned long long elapsed = io_metric(root_fd, "discard_ns");

		snprintf(expected, sizeof(expected), "\"mean_operation_ns\":{\"discard\":\"%llu\"}", elapsed);
		check(elapsed > 0 && report && getline(&row, &capacity, report) > 0 &&
		      strstr(row, "\"discard_calls\":\"1\"") &&
		      strstr(row, "\"discard_bytes\":\"4096\"") && strstr(row, expected),
		      "FITRIM SQLite delta preserves discard bytes and timing");
		fclose(report);
		free(row);
	}
	free(aligned);
	close(raw);
	check(mount(NULL, ROOT, "compressfs", MS_REMOUNT,
		    "no_pair_readahead,max_folio_order=0") < 0 && errno == EOPNOTSUPP,
	      "reject mixed remount containing an immutable folio change");
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0 && posix_fadvise(fd, CHUNK - 4096, 8192, POSIX_FADV_WILLNEED) == 0 &&
	      io_metric(root_fd, "readahead_pairs") == 1,
	      "pair adjacent extents on a writable indexed mount");
	check(posix_fadvise(fd, 0, 0, POSIX_FADV_DONTNEED) == 0 &&
	      mount(NULL, ROOT, "compressfs", MS_REMOUNT, "no_pair_readahead") == 0 &&
	      posix_fadvise(fd, CHUNK - 4096, 8192, POSIX_FADV_WILLNEED) == 0 &&
	      io_metric(root_fd, "readahead_pairs") == 1,
	      "disable paired readahead without remounting the device");
	check(posix_fadvise(fd, 0, 0, POSIX_FADV_DONTNEED) == 0 &&
	      mount(NULL, ROOT, "compressfs", MS_REMOUNT, "pair_readahead") == 0 &&
	      posix_fadvise(fd, CHUNK - 4096, 8192, POSIX_FADV_WILLNEED) == 0 &&
	      io_metric(root_fd, "readahead_pairs") == 2,
	      "restore paired readahead on the existing mount");
	close(root_fd);
	/* Exercise both boundary seconds, where generic ktime conversion saturates. */
	struct timespec endpoints[] = {{-9223372037LL, 145224192}, {9223372036LL, 854775807}};

	check(futimens(fd, endpoints) == 0 && fstat(fd, &source) == 0 &&
	      source.st_atim.tv_sec == endpoints[0].tv_sec &&
	      source.st_atim.tv_nsec == endpoints[0].tv_nsec &&
	      source.st_mtim.tv_sec == endpoints[1].tv_sec &&
	      source.st_mtim.tv_nsec == endpoints[1].tv_nsec,
	      "set both endpoints of the indexed timestamp range");
	endpoints[0].tv_nsec--;
	check(futimens(fd, endpoints) < 0 && errno == EOVERFLOW,
	      "reject a timestamp below the indexed range");
	endpoints[0].tv_nsec++;
	endpoints[1].tv_nsec++;
	check(futimens(fd, endpoints) < 0 && errno == EOVERFLOW,
	      "reject a timestamp above the indexed range");
	endpoints[0].tv_nsec++;
	endpoints[1].tv_nsec -= 2;
	check(futimens(fd, endpoints) == 0 && fstat(fd, &source) == 0 &&
	      source.st_atim.tv_sec == endpoints[0].tv_sec &&
	      source.st_atim.tv_nsec == endpoints[0].tv_nsec &&
	      source.st_mtim.tv_sec == endpoints[1].tv_sec &&
	      source.st_mtim.tv_nsec == endpoints[1].tv_nsec,
	      "preserve nanoseconds inside both boundary seconds");
	struct timespec updated_times[] = {{0, UTIME_OMIT}, {4321, 123}};
	check(utimensat(AT_FDCWD, ROOT "/sample", updated_times, 0) == 0 &&
	      stat(ROOT "/sample", &source) == 0 && source.st_mtim.tv_sec == 4321 &&
	      source.st_mtim.tv_nsec == 123,
	      "update the imported inode modification time");
	check(stat(ROOT "/inside/alias", &alias) == 0 && alias.st_ino == source.st_ino &&
	      alias.st_nlink == 2 && alias.st_mtim.tv_nsec == 123,
	      "timestamp update preserves the imported alias");
	root_fd = open_file(ROOT);
	unsigned long long windows = io_metric(root_fd, "write_windows");

	check(pwrite(fd, "TAIL", 4, CHUNK) == 4 &&
	      pread(fd, data, sizeof(data), CHUNK - 4) == sizeof(data) &&
	      !memcmp(data, "IIIITAIL", sizeof(data)),
	      "overwrite invalidates the prefetched indexed tail");
	/* The payload and both leaves share a window. The slot is separate. */
	check(io_metric(root_fd, "write_windows") - windows <= 2,
	      "indexed overwrite batches both leaves with its payload");
	close(root_fd);
	check(pwrite(fd, "tail", 4, CHUNK) == 4 && fsync(fd) == 0,
	      "restore the source after testing writable paired readahead");
	close(fd);
	check(mkdir(ROOT "/work", 0755) == 0, "mkdir on the NVMe partition");
	verify_indexed_mount_lifecycle();
	struct timespec epoch[] = {{0, UTIME_OMIT}, {0, 0}};
	struct stat dir;

	partition_namespace_churn(device);
	partition_artifact_churn();
	partition_sparse_copy();
	check(utimensat(AT_FDCWD, ROOT "/work/sparse-copy", indexed_boundary_times, 0) == 0,
	      "commit both timestamp endpoints on the sparse partition file");
	check(mkdir(ROOT "/work/sticky", 01777) == 0 &&
	      stat(ROOT "/work/sticky", &dir) == 0 && (dir.st_mode & S_ISVTX) &&
	      chmod(ROOT "/work/sticky", 0777) == 0 &&
	      chown(ROOT "/work/sticky", 0, 3456) == 0 &&
	      chmod(ROOT "/work/sticky", 03777) == 0,
	      "create and update an indexed shared directory");
	fd = open(ROOT "/work/sticky/owned", O_CREAT | O_EXCL | O_WRONLY, 0644);
	check(fd >= 0 && fchmod(fd, 01644) == 0 && fstat(fd, &dir) == 0 &&
	      (dir.st_mode & 07777) == 01644 && close(fd) == 0,
	      "preserve the sticky bit on a regular indexed file");
	verify_partition_shared_directory(true);
	partition_range_copy();
	partition_indexed_model(device);
	partition_indexed_append(device);
	partition_indexed_file_locks();
	partition_indexed_trim_race(device);
	verify_partition_short_write();
	partition_file_commands();
	punch_indexed_fixture();
	check(mkdir(ROOT "/work/empty", 0755) == 0 &&
	      utimensat(AT_FDCWD, ROOT "/work", epoch, 0) == 0 &&
	      rmdir(ROOT "/work/empty") == 0 &&
	      stat(ROOT "/work", &dir) == 0 && dir.st_mtim.tv_sec > 0,
	      "rmdir updates the parent directory time");
	fd = open(ROOT "/work/input", O_CREAT | O_EXCL | O_WRONLY, 0644);
	check(fd >= 0 && futimens(fd, epoch) == 0 && write(fd, "persist", 7) == 7 &&
	      fsync(fd) == 0 && fstat(fd, &source) == 0 && source.st_mtim.tv_sec > 0 &&
	      source.st_ctim.tv_sec > 0, "write updates the file timestamps");
	check(ftruncate(fd, 8) == 0 && futimens(fd, epoch) == 0 &&
	      ftruncate(fd, 7) == 0 && fstat(fd, &source) == 0 &&
	      source.st_mtim.tv_sec > 0 && source.st_ctim.tv_sec > 0,
	      "truncate updates the file timestamps");
	close(fd);
	check(utimensat(AT_FDCWD, ROOT "/work", epoch, 0) == 0 &&
	      rename(ROOT "/work/input", ROOT "/work/output") == 0 &&
	      stat(ROOT "/work", &dir) == 0 && dir.st_mtim.tv_sec > 0,
	      "rename updates the parent directory time");
	check(utimensat(AT_FDCWD, ROOT, epoch, 0) == 0 &&
	      link(ROOT "/work/output", ROOT "/temporary") == 0 &&
	      stat(ROOT, &dir) == 0 && dir.st_mtim.tv_sec > 0,
	      "link updates the destination directory time");
	check(utimensat(AT_FDCWD, ROOT, epoch, 0) == 0 &&
	      unlink(ROOT "/temporary") == 0 &&
	      stat(ROOT, &dir) == 0 && dir.st_mtim.tv_sec > 0,
	      "unlink updates the parent directory time");
	struct stat before_attrs, after_attrs, reopened;
	check(stat(ROOT "/work/output", &before_attrs) == 0, "stat before chmod");
	usleep(20000);
	check(chmod(ROOT "/work/output", 0600) == 0, "chmod indexed file");
	check(stat(ROOT "/work/output", &after_attrs) == 0, "stat after chmod");
	check((after_attrs.st_ctim.tv_sec > before_attrs.st_ctim.tv_sec ||
	       (after_attrs.st_ctim.tv_sec == before_attrs.st_ctim.tv_sec &&
		after_attrs.st_ctim.tv_nsec > before_attrs.st_ctim.tv_nsec)),
	      "chmod advances indexed ctime");
	before_attrs = after_attrs;
	usleep(20000);
	check(chown(ROOT "/work/output", 1234, 2345) == 0, "chown indexed file");
	check(stat(ROOT "/work/output", &after_attrs) == 0, "stat after chown");
	check((after_attrs.st_ctim.tv_sec > before_attrs.st_ctim.tv_sec ||
	       (after_attrs.st_ctim.tv_sec == before_attrs.st_ctim.tv_sec &&
		after_attrs.st_ctim.tv_nsec > before_attrs.st_ctim.tv_nsec)),
	      "chown advances indexed ctime");
	before_attrs = after_attrs;
	usleep(20000);
	check(chmod(ROOT "/work/output", 0600) == 0 &&
	      stat(ROOT "/work/output", &after_attrs) == 0 &&
	      (after_attrs.st_ctim.tv_sec > before_attrs.st_ctim.tv_sec ||
	       (after_attrs.st_ctim.tv_sec == before_attrs.st_ctim.tv_sec &&
		after_attrs.st_ctim.tv_nsec > before_attrs.st_ctim.tv_nsec)),
	      "chmod with the existing mode advances indexed ctime");
	before_attrs = after_attrs;
	usleep(20000);
	check(chown(ROOT "/work/output", (uid_t)-1, (gid_t)-1) == 0 &&
	      stat(ROOT "/work/output", &after_attrs) == 0 &&
	      after_attrs.st_uid == before_attrs.st_uid && after_attrs.st_gid == before_attrs.st_gid &&
	      (after_attrs.st_ctim.tv_sec > before_attrs.st_ctim.tv_sec ||
	       (after_attrs.st_ctim.tv_sec == before_attrs.st_ctim.tv_sec &&
		after_attrs.st_ctim.tv_nsec > before_attrs.st_ctim.tv_nsec)),
	      "chown without owner changes advances indexed ctime");
	verify_indexed_tmpfile();
	verify_indexed_cold_write(device);
	create_live_indexed_symlink();
	if (getenv("compressfs_indexed_write_latency"))
		indexed_foreground_latency(device);
	if (access("/opt/lean/bin/lean", X_OK) == 0)
		verify_partition_lean();
	root_fd = open_file(ROOT);
	struct fstrim_range all = { .len = UINT64_MAX };

	check(ioctl(root_fd, FITRIM, &all) == 0 && all.len > 4096,
	      "trim the indexed volume after live updates");
	unsigned long long candidates = report_metric(root_fd, STATS_XATTR, "recompress_candidates");

	check(candidates > 0, "leave multi-block extents for the offline accounting cross-check");
	printf("VM: indexed mounted recompress_candidates=%llu\n", candidates);
	close(root_fd);
	check(umount(ROOT) == 0, "unmount the written NVMe partition");
	expect_offline_check(device, "-n", NULL, 0);
	expect_device_maintenance_format(device, "reclaim", "--indexed", NULL, 0);
	expect_device_maintenance_format(device, "trim-device", "--indexed", "--force", 0);
	check(mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "remount the written NVMe partition");
	check(stat(ROOT "/work/output", &reopened) == 0 &&
	      reopened.st_ctim.tv_sec == after_attrs.st_ctim.tv_sec &&
	      reopened.st_ctim.tv_nsec == after_attrs.st_ctim.tv_nsec,
	      "remount preserved ctime from chown without owner changes");
	check(stat(ROOT "/work/sticky/owned", &reopened) == 0 &&
	      (reopened.st_mode & S_ISVTX), "remount preserved regular file sticky bit");
	verify_final_partition_artifact();
	if (access("/opt/lean/bin/lean", X_OK) == 0) {
		compare_partition_lean_outputs();
		puts("VM: all three Lean outputs match the guest RAM reference after remount");
		consume_partition_lean();
	}
	verify_indexed_partition_file(0600);
	verify_live_indexed_symlink();
	verify_indexed_symlink_metadata();
	verify_published_tmpfile();
	verify_partition_archive_file();
	verify_partition_sparse_file();
	verify_partition_boundary_times();
	verify_partition_shared_directory(false);
	verify_indexed_punched_file();
	static const char * const fields[] = {
		"sequence", "volume_uuid_hi", "volume_uuid_lo", "inode_number",
		"checkpoint_roots", "checkpoint_degraded",
		"logical_bytes", "mapped_bytes", "stored_bytes", "allocated_bytes",
		"raw_extents", "zstd_extents",
	};
	unsigned long long live[sizeof(fields) / sizeof(fields[0])];
	char offline[1024], inode[32];
	int sample = open_file(ROOT "/sample");
	unsigned long long live_volume[sizeof(fields) / sizeof(fields[0])];
	int volume_fd = open_file(ROOT);
	struct stat volume_stat;

	check(fstat(volume_fd, &volume_stat) == 0, "read the mounted volume root identity");
	for (size_t i = 0; i < sizeof(fields) / sizeof(fields[0]); i++)
		live_volume[i] = !strcmp(fields[i], "inode_number") ? volume_stat.st_ino :
			report_metric(volume_fd, STATS_XATTR, fields[i]);
	close(volume_fd);

	for (size_t i = 0; i < sizeof(fields) / sizeof(fields[0]); i++)
		live[i] = report_metric(sample, STATS_XATTR, fields[i]);
	snprintf(inode, sizeof(inode), "%llu", report_metric(sample, STATS_XATTR, "inode_number"));
	check(close(sample) == 0, "close the accounting sample");
	char *series[] = {"/cfsstat", "--record-series", "/series.sqlite", ROOT, "3", "10", NULL};

	series[4] = "0";
	expect_partition_command(series, 1);
	check(access("/series.sqlite", F_OK) < 0 && errno == ENOENT,
	      "invalid series arguments leave no database");
	series[4] = "3";
	uint64_t series_start = monotonic_ns();
	run_partition_command(series);
	check(monotonic_ns() - series_start >= 20000000,
	      "three series samples wait through two intervals");
	export_stats("/series.sqlite", "/series.jsonl", false);
	FILE *series_history = fopen("/series.jsonl", "r");
	char *series_row = NULL;
	size_t row_capacity = 0;

	check(series_history != NULL, "open the mounted series export");
	for (unsigned int i = 0; i < 3; i++)
		check(getline(&series_row, &row_capacity, series_history) > 0 &&
		      strstr(series_row, "mount_id_hi") && strstr(series_row, "volume_uuid_hi"),
		      "series row records mount and volume identity");
	check(getline(&series_row, &row_capacity, series_history) < 0 &&
	      feof(series_history) && fclose(series_history) == 0, "exactly three series samples");
	free(series_row);
	char *inventory[] = {"/cfsstat", "--record-inventory", "/inventory.sqlite", ROOT, NULL};

	check((mkdir("/proc", 0755) == 0 || errno == EEXIST) &&
	      mount("proc", "/proc", "proc", 0, NULL) == 0,
	      "mount procfs for descriptor-based inventory");
	check(mount("tmpfs", ROOT "/work/sticky", "tmpfs", 0, NULL) == 0,
	      "hide an indexed directory behind a nested mount");
	int outside = open(ROOT "/work/sticky/not-indexed", O_CREAT | O_EXCL | O_WRONLY, 0600);

	check(outside >= 0 && close(outside) == 0, "populate the nested inventory mount");
	run_partition_command(inventory);
	check(umount(ROOT "/work/sticky") == 0, "release the nested inventory mount");
	check(umount("/proc") == 0 && rmdir("/proc") == 0, "release inventory procfs");
	export_stats("/inventory.sqlite", "/inventory.jsonl", false);
	FILE *inventory_history = fopen("/inventory.jsonl", "r");
	char inventory_row[2048], identity[64], sequence_field[64];
	unsigned int sample_rows = 0, inventory_rows = 0;

	check(inventory_history != NULL, "open the mounted inventory export");
	snprintf(identity, sizeof(identity), "\"inode_number\":\"%s\"", inode);
	snprintf(sequence_field, sizeof(sequence_field), "\"sequence\":\"%llu\"", live[0]);
	while (fgets(inventory_row, sizeof(inventory_row), inventory_history)) {
		check(strstr(inventory_row, sequence_field) && strstr(inventory_row, "\"file_path_hex\""),
		      "mounted inventory rows share the captured checkpoint");
		sample_rows += strstr(inventory_row, identity) != NULL;
		inventory_rows++;
	}
	check(fclose(inventory_history) == 0 && inventory_rows > 1 && sample_rows == 1,
	      "mounted inventory counts a hard-linked file once");
	verify_accounting_series_unmount(device, true);
	check(mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "mount for the accounting series unmount check");
	verify_accounting_series_unmount(device, false);
	inspect_device("--indexed", device, inode, offline, sizeof(offline));
	for (size_t i = 0; i < sizeof(fields) / sizeof(fields[0]); i++)
		check(metric_value(offline, fields[i]) == live[i], fields[i]);
	char *record[] = {"/cfsstat", "--record-offline-file", "/offline.sqlite",
			  (char *)device, inode, NULL};
	run_partition_command(record);
	char *record_volume[] = {"/cfsstat", "--record-offline-volume", "/offline.sqlite",
				 (char *)device, NULL};
	run_partition_command(record_volume);
	export_stats("/offline.sqlite", "/offline.jsonl", false);
	FILE *history = fopen("/offline.jsonl", "r");
	char row[2048];
	check(history && fgets(row, sizeof(row), history) &&
	      strstr(row, "\"source_path_hex\":\"2f6465762f6e766d65306e317031\"") &&
	      strstr(row, "\"offline\":\"1\"") && strstr(row, "\"io\":{}"),
	      "export the offline file sample with its source identity");
	for (size_t i = 0; i < sizeof(fields) / sizeof(fields[0]); i++) {
		char field[64];

		snprintf(field, sizeof(field), "\"%s\":\"%llu\"", fields[i], live[i]);
		check(strstr(row, field) != NULL, fields[i]);
	}
	check(fgets(row, sizeof(row), history) &&
	      strstr(row, "\"source_path_hex\":\"2f6465762f6e766d65306e317031\"") &&
	      strstr(row, "\"offline\":\"1\"") && strstr(row, "\"io\":{}") &&
	      fgetc(history) == EOF && fclose(history) == 0,
	      "export the offline volume sample with its source identity");
	for (size_t i = 0; i < sizeof(fields) / sizeof(fields[0]); i++) {
		char field[64];

		snprintf(field, sizeof(field), "\"%s\":\"%llu\"", fields[i], live_volume[i]);
		check(strstr(row, field) != NULL, fields[i]);
	}

	puts("VM: mounted and offline indexed file and volume accounting agree");
}

enum symlink_probe {
	SYMLINK_FULL,
	SYMLINK_COMMIT,
	SYMLINK_PREFLUSH_FAULT,
	SYMLINK_FINAL_FAULT,
	SYMLINK_RECOVER_OLD,
	SYMLINK_RECOVER_NEW,
};

static void indexed_symlink_powercut(enum symlink_probe probe)
{
	bool recovered = probe == SYMLINK_RECOVER_OLD || probe == SYMLINK_RECOVER_NEW;
	struct statfs space;
	struct stat info;
	char target[8];
	int root, fd;

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "symlink devtmpfs");
	load("/compressfs.ko", "");
	const char *device = probe_device();

	check(mount(device, ROOT, "compressfs", recovered ? MS_RDONLY : 0,
		    "verify_allocations") == 0, "mount indexed symlink test volume");
	root = open_file(ROOT);
	if (probe == SYMLINK_FULL) {
		check(fstatfs(root, &space) == 0 && space.f_bavail == 2,
		      "leave exactly enough blocks to stage the symlink extent and its index");
		for (int attempt = 0; attempt < 2; attempt++) {
			check(symlink("sample", ROOT "/sym") < 0 && errno == ENOSPC,
			      "symlink reports ENOSPC after staging the target extent");
			check(lstat(ROOT "/sym", &info) < 0 && errno == ENOENT &&
			      fstatfs(root, &space) == 0 && space.f_bavail == 2 &&
			      report_metric(root, STATS_XATTR, "sequence") == 0,
			      "failed symlink publishes neither its name nor reservations");
		}
		check(io_metric(root, "write_bytes") == 4 * 4096,
		      "both attempts staged target and extent metadata without publishing");
	} else if (!recovered) {
		int result = symlink("sample", ROOT "/sym");
		int error = errno;

		if (probe == SYMLINK_COMMIT) {
			check(result == 0 && fsync(root) == 0,
			      "commit a symlink before cutting power");
		} else {
			bool final = probe == SYMLINK_FINAL_FAULT;

			check(result < 0 && (error == EIO || error == ENODATA) &&
			      lstat(ROOT "/sym", &info) < 0 && errno == ENOENT &&
			      report_metric(root, STATS_XATTR, "sequence") == 0 &&
			      report_metric(root, STATS_XATTR, "frozen") == final &&
			      report_metric(root, STATS_XATTR, "checkpoint_error_stage") == (final ? 6 : 0) &&
			      io_metric(root, "preflush_errors") == !final &&
			      io_metric(root, "final_flush_errors") == final,
			      "failed symlink flush preserves the live generation without the new name");
		}
		puts("COMPRESSFS_INDEXED_SYMLINK_CUT");
		for (;;)
			pause();
	} else if (probe == SYMLINK_RECOVER_OLD) {
		check(report_metric(root, STATS_XATTR, "sequence") == 0 &&
		      lstat(ROOT "/sym", &info) < 0 && errno == ENOENT,
		      "recover the old generation without a partially published link");
	} else {
		check(report_metric(root, STATS_XATTR, "sequence") == 1 &&
		      readlink(ROOT "/sym", target, sizeof(target)) == 6 &&
		      !memcmp(target, "sample", 6), "recover the committed symbolic link target");
	}
	fd = open_file(probe == SYMLINK_RECOVER_NEW ? ROOT "/sym" : ROOT "/sample");
	check(read(fd, target, sizeof(target)) == 4 && !memcmp(target, "seed", 4),
	      "read the original data after disk-full failure or power cut");
	close(fd);
	close(root);
	check(umount(ROOT) == 0, "unmount indexed symlink test volume");
}

static void indexed_tmpfile_powercut(bool recovered)
{
	struct stat info;
	struct statfs space;
	char bytes[4];
	int fd, root;

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "tmpfile power-cut devtmpfs");
	load("/compressfs.ko", "");
	const char *device = probe_device();

	if (!recovered) {
		check(mount(device, ROOT, "compressfs", 0, "verify_allocations") == 0,
		      "mount before the tmpfile power cut");
		root = open_file(ROOT);
		uint64_t walks = io_metric(root, "indexed_prepare_inode_walk_ns");
		fd = open(ROOT, O_TMPFILE | O_RDWR, 0600);
		check(fd >= 0 && fstat(fd, &info) == 0 && info.st_ino == 3 && info.st_nlink == 0,
		      "append an unnamed inode before cutting power");
		const char *safety = getenv("compressfs_test_indexed_safety");
		if (safety && !strcmp(safety, "2"))
			check(io_metric(root, "indexed_prepare_inode_walk_ns") == walks,
			      "validate the appended inode from the rightmost inode path");
		check(close(root) == 0 && write(fd, "held", 4) == 4 && fsync(fd) == 0,
		      "sync an unnamed inode before cutting power");
		puts("COMPRESSFS_INDEXED_TMPFILE_CUT");
		for (;;)
			pause();
	}
	check(mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "inspect the crashed tmpfile read-only");
	root = open_file(ROOT);
	check(report_metric(root, STATS_XATTR, "sequence") == 2 &&
	      report_metric(root, STATS_XATTR, "orphan_inodes") == 1 &&
	      report_metric(root, STATS_XATTR, "orphan_allocated_bytes") == 4096 &&
	      fstatfs(root, &space) == 0 && space.f_bfree > 0 && !space.f_bavail,
	      "read-only mount retains the orphan checkpoint");
	record_volume_sample("/tmpfile.sqlite");
	DIR *directory = opendir(ROOT);
	struct dirent *entry;
	unsigned int names = 0;

	check(directory != NULL, "open crashed tmpfile directory");
	while ((entry = readdir(directory))) {
		if (!strcmp(entry->d_name, ".") || !strcmp(entry->d_name, ".."))
			continue;
		check(!strcmp(entry->d_name, "keep"), "an unnamed file stays outside the namespace");
		names++;
	}
	check(names == 1 && closedir(directory) == 0, "preserve the only named entry");
	close(root);
	check(umount(ROOT) == 0, "detach the crashed tmpfile checkpoint for offline accounting");
	char *offline[] = {"/cfsstat", "--record-offline-volume", "/tmpfile.sqlite", (char *)device, NULL};
	char *compare[] = {"/cfsstat", "--check-space", "/tmpfile.sqlite", "1", "2", NULL};

	run_partition_command(offline);
	run_partition_command(compare);
	check(mount(device, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "recover the crashed tmpfile on writable mount");
	root = open_file(ROOT);
	check(report_metric(root, STATS_XATTR, "sequence") == 3 &&
	      !report_metric(root, STATS_XATTR, "orphan_inodes") &&
	      report_metric(root, STATS_XATTR, "retained_payload_bytes") == 4096 &&
	      fstatfs(root, &space) == 0 && space.f_bavail > 0 && space.f_bavail == space.f_bfree,
	      "retire the orphan while retaining the preceding checkpoint allocations");
	const char *safety = getenv("compressfs_test_indexed_safety");
	if (safety && !strcmp(safety, "2"))
		check(!io_metric(root, "indexed_prepare_inode_walk_ns"),
		      "recover the final one-extent orphan from its changed paths");
	fd = open(ROOT "/replacement", O_CREAT | O_EXCL | O_RDWR, 0644);
	check(fd >= 0 && fstat(fd, &info) == 0 && info.st_ino == 4 &&
	      write(fd, "new!", 4) == 4 && fsync(fd) == 0 && close(fd) == 0,
	      "create a replacement without reusing the retired inode number");
	fd = open_file(ROOT "/keep");
	check(read(fd, bytes, sizeof(bytes)) == sizeof(bytes) && !memcmp(bytes, "keep", sizeof(bytes)),
	      "tmpfile recovery preserves the neighboring file");
	close(fd);
	close(root);
	check(umount(ROOT) == 0, "unmount the recovered tmpfile fixture");
}

static void unlink_powercut(bool recovered, bool indexed)
{
	const char *device;
	int fd, root;

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "paged unlink devtmpfs");
	load("/compressfs.ko", "");
	device = probe_device();
	if (!recovered) {
		check(mount(device, ROOT, "compressfs", 0, "verify_allocations") == 0,
		      "mount before the unlink power cut");
		fd = open(ROOT "/sample", O_RDWR);
		check(fd >= 0 && unlink(ROOT "/sample") == 0 &&
		      pwrite(fd, "held", 4, 0) == 4 && fsync(fd) == 0,
		      "sync data through an open descriptor after unlink");
		if (indexed) {
			root = open_file(ROOT);
			unsigned long long metadata =
				report_metric(root, STATS_XATTR, "retained_metadata_bytes");
			unsigned long long payload =
				report_metric(root, STATS_XATTR, "retained_payload_bytes");

			check(metadata > 0 && payload > 0 &&
			      report_metric(root, STATS_XATTR, "retained_only_bytes") == metadata + payload,
			      "mounted accounting splits nonzero recovery metadata and payload");
			unsigned long long current_metadata =
				report_metric(root, STATS_XATTR, "metadata_allocated_bytes");
			unsigned long long slots =
				report_metric(root, STATS_XATTR, "checkpoint_slot_bytes");

			check(current_metadata == 3 * 4096 && slots == 2 * 4096 &&
			      slots + current_metadata + metadata + payload +
			      report_metric(root, STATS_XATTR, "allocated_bytes") +
			      report_metric(root, STATS_XATTR, "free_data_bytes") ==
			      report_metric(root, STATS_XATTR, "filesystem_bytes"),
			      "indexed accounting reconciles the full formatted capacity");
			printf("retained_metadata_bytes=%llu\nretained_payload_bytes=%llu\n"
			       "metadata_allocated_bytes=%llu\ncheckpoint_slot_bytes=%llu\n",
			       metadata, payload, current_metadata, slots);
			close(root);
		}
		puts(indexed ? "COMPRESSFS_INDEXED_UNLINK_CUT" : "COMPRESSFS_PAGED_UNLINK_CUT");
		for (;;)
			pause();
	}
	check(mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "mount the crashed orphan read-only");
	root = open_file(ROOT);
	check(report_metric(root, STATS_XATTR, "sequence") == 2 &&
	      access(ROOT "/sample", F_OK) < 0 && errno == ENOENT,
	      "read-only remount preserves the unlink and orphan checkpoint");
	close(root);
	check(umount(ROOT) == 0, "unmount the crashed orphan read-only");
	check(mount(device, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "recover the crashed orphan on writable mount");
	root = open_file(ROOT);
	check(report_metric(root, STATS_XATTR, "sequence") == 3 &&
	      report_metric(root, STATS_XATTR, "retained_only_bytes") > 0 &&
	      access(ROOT "/sample", F_OK) < 0 && errno == ENOENT,
	      "retirement preserves the unlink and protects the prior checkpoint");
	if (indexed)
		check(io_metric(root, "write_windows") == 2,
		      "indexed orphan retirement batches extent and inode pages before publishing");
	fd = open(ROOT "/replacement", O_RDWR | O_CREAT | O_EXCL, 0644);
	check(fd >= 0 && write(fd, "new!", 4) == 4 && fsync(fd) == 0,
	      "create a replacement after orphan recovery");
	if (indexed) {
		struct stat info;
		char bytes[4];

		check(fstat(fd, &info) == 0 && info.st_ino == 4 &&
		      pread(fd, bytes, sizeof(bytes), 0) == sizeof(bytes) &&
		      !memcmp(bytes, "new!", sizeof(bytes)),
		      "indexed inode numbers advance after orphan recovery");
		int retained = open_file(ROOT "/keep");
		check(pread(retained, bytes, sizeof(bytes), 0) == sizeof(bytes) &&
		      !memcmp(bytes, "keep", sizeof(bytes)), "indexed orphan recovery preserves its neighbor");
		close(retained);
	}
	close(fd);
	close(root);
	check(umount(ROOT) == 0, "unmount paged replacement after recovery");
}

static void verify_recovered_indexed_overwrite(void)
{
	const char *sequence = getenv("compressfs_recovered_sequence");
	unsigned char *expected = malloc(3 * CHUNK);

	check(expected && sequence && (!strcmp(sequence, "0") || !strcmp(sequence, "1")),
	      "prepare the expected recovered indexed overwrite");
	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "overwrite recovery devtmpfs");
	load("/compressfs.ko", "");
	const char *device = probe_device();
	check(mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "mount the recovered indexed overwrite checkpoint");
	int root = open_file(ROOT);
	int fd = open_file(ROOT "/sample");
	struct stat st;

	check(report_metric(root, STATS_XATTR, "sequence") == (unsigned int)(sequence[0] - '0') &&
	      fstat(fd, &st) == 0 && st.st_size == 3 * CHUNK,
	      "mounted overwrite recovery selects the same checkpoint as fsck");
	for (unsigned int chunk = 0; chunk < 3; chunk++)
		memset(expected + chunk * CHUNK, 'A' + chunk, CHUNK);
	if (sequence[0] == '1')
		memcpy(expected + 2 * CHUNK - 4, "new-data", 8);
	for (size_t offset = 0; offset < 3 * CHUNK; offset += 4096)
		check_window(fd, expected, 3 * CHUNK, offset, 4096);
	close(fd);
	close(root);
	check(umount(ROOT) == 0, "unmount the recovered indexed overwrite checkpoint");
	check(mount(device, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount the recovered indexed overwrite checkpoint writable");
	root = open_file(ROOT);
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0 && pwrite(fd, "resumed!", 8, CHUNK) == 8 && fsync(fd) == 0 &&
	      report_metric(root, STATS_XATTR, "sequence") == (unsigned int)(sequence[0] - '0' + 1),
	      "publish and sync the next indexed generation after recovery");
	memcpy(expected + CHUNK, "resumed!", 8);
	check_window(fd, expected, 3 * CHUNK, CHUNK - 8, 24);
	close(fd);
	close(root);
	free(expected);
	check(umount(ROOT) == 0, "unmount after publishing the resumed indexed write");
	puts("COMPRESSFS_INDEXED_OVERWRITE_RECOVERED");
}

static ssize_t indexed_write_during_sync(int fd, int root, const char *probe)
{
	bool freeze = !strcmp(probe, "freeze");
	bool fiemap = !strcmp(probe, "fiemap");
	unsigned long long waits = io_metric(root, "checkpoint_slot_waits");
	pid_t child = fork();
	int status;

	check(child >= 0, "fork the delayed indexed writer");
	if (child == 0) {
		check(pwrite(fd, "new-data", 8, 2 * CHUNK - 4) == 8, "publish the delayed write");
		_exit(0);
	}
	for (unsigned int attempt = 0; attempt < 400 &&
	     !io_metric(root, "checkpoint_slot_busy"); attempt++)
		usleep(5000);
	check(io_metric(root, "checkpoint_slot_busy") == 1 &&
	      report_metric(root, STATS_XATTR, "sequence") == 0,
	      "observe the old checkpoint while the writer owns the slot");
	int clean = open_file(ROOT "/tail");
	char byte;

	check(pread(clean, &byte, 1, 0) == 1 && byte == 'D',
	      "read an unrelated inode while the checkpoint slot is held");
	if (fiemap) {
		struct fiemap map = { .fm_length = UINT64_MAX, .fm_flags = FIEMAP_FLAG_SYNC };

		check(ioctl(clean, FS_IOC_FIEMAP, &map) == 0 && map.fm_mapped_extents &&
		      io_metric(root, "checkpoint_slot_busy") == 1 &&
		      report_metric(root, STATS_XATTR, "sequence") == 0,
		      "synchronized FIEMAP on a clean inode does not wait for another writer");
	}
	check(close(clean) == 0, "close the unrelated file");
	if (freeze)
		check(ioctl(root, FIFREEZE, 0) == 0, "freeze drains the delayed indexed write");
	else if (fiemap) {
		struct fiemap map = { .fm_length = UINT64_MAX, .fm_flags = FIEMAP_FLAG_SYNC };

		check(ioctl(fd, FS_IOC_FIEMAP, &map) == 0 && map.fm_mapped_extents == 3,
		      "synchronized FIEMAP waits for the delayed indexed write");
	} else
		check(syncfs(root) == 0 && io_metric(root, "checkpoint_slot_waits") > waits,
		      "syncfs waits for indexed publication");
	check(!io_metric(root, "checkpoint_slot_busy") &&
	      report_metric(root, STATS_XATTR, "sequence") == 1,
	      "the sync operation observes the published generation");
	if (freeze)
		check(ioctl(root, FITHAW, 0) == 0, "thaw the committed indexed volume");
	check(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
	      WEXITSTATUS(status) == 0, "join the delayed indexed writer");
	printf("VM: %s waited for delayed indexed publication\n", fiemap ? "FIEMAP" : freeze ? "freeze" : "syncfs");
	return 8;
}

static void indexed_punch_powercut(bool fault, bool final)
{
	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "indexed punch devtmpfs");
	load("/compressfs.ko", "");
	const char *device = probe_device();
	check(mount(device, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount indexed punch power-cut fixture");
	int fd = open(ROOT "/sample", O_RDWR);
	int root = open_file(ROOT);
	unsigned long long windows = io_metric(root, "write_windows");
	char edges[8];
	bool write_fault = getenv("compressfs_indexed_fault_write") != NULL;

	check(fd >= 0, "open indexed punch power-cut file");
	const char *delay_probe = getenv("compressfs_indexed_sync_delay");
	ssize_t operation = delay_probe ?
		indexed_write_during_sync(fd, root, delay_probe) :
		write_fault ? pwrite(fd, "new-data", 8, 2 * CHUNK - 4) :
		fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, CHUNK - 4, CHUNK + 8);
	int error = errno;

	if (fault) {
		check(operation < 0 && (error == EIO || error == ENODATA),
		      "indexed data change returns the injected I/O error");
		check(!io_metric(root, "indexed_write_commits") &&
		      !io_metric(root, "indexed_write_committed_bytes"),
		      "failed publication does not account committed user bytes");
		check(report_metric(root, STATS_XATTR, "sequence") == 0 &&
		      report_metric(root, STATS_XATTR, "frozen") == final &&
		      report_metric(root, STATS_XATTR, "checkpoint_error_stage") == (final ? 6 : 0) &&
		      io_metric(root, "preflush_errors") == !final &&
		      io_metric(root, "final_flush_errors") == final,
		      "indexed data change preserves live generation and reports the flush failure");
		check(pread(fd, edges, sizeof(edges), CHUNK - 8) == sizeof(edges) &&
		      !memcmp(edges, "AAAAAAAA", sizeof(edges)) &&
		      pread(fd, edges, sizeof(edges), CHUNK) == sizeof(edges) &&
		      !memcmp(edges, "BBBBBBBB", sizeof(edges)) &&
		      pread(fd, edges, sizeof(edges), 2 * CHUNK - 4) == sizeof(edges) &&
		      !memcmp(edges, "BBBBCCCC", sizeof(edges)),
		      "failed indexed data change leaves original data visible");
		struct fiemap map = { .fm_length = UINT64_MAX };
		check(ioctl(fd, FS_IOC_FIEMAP, &map) == 0 && map.fm_mapped_extents,
		      "unsynchronized FIEMAP can inspect the old indexed mappings");
		unsigned int mapped = map.fm_mapped_extents;

		map.fm_flags = FIEMAP_FLAG_SYNC;
		int mapped_sync = ioctl(fd, FS_IOC_FIEMAP, &map);

		check(final ? mapped_sync < 0 && errno == EIO :
		      mapped_sync == 0 && map.fm_mapped_extents == mapped,
		      "synchronized FIEMAP rejects uncertain publication and permits a clean rollback");
		if (write_fault && final) {
			record_volume_sample("/frozen.sqlite");
			export_stats("/frozen.sqlite", "/frozen.jsonl", false);
			char *saved = NULL;
			size_t capacity = 0;
			FILE *history = fopen("/frozen.jsonl", "r");
			char expected_error[48];

			snprintf(expected_error, sizeof(expected_error), "\"checkpoint_error\":\"%d\"", error);
			check(history && getline(&saved, &capacity, history) > 0 &&
			      strstr(saved, expected_error) &&
			      strstr(saved, "\"checkpoint_error_stage\":\"6\"") &&
			      strstr(saved, "\"checkpoint_fallback_error\":\"0\"") &&
			      strstr(saved, "\"frozen\":\"1\"") &&
			      strstr(saved, "\"indexed_write_committed_bytes\":\"0\"") &&
			      fclose(history) == 0,
			      "persist the frozen checkpoint and failed publication in SQLite");
			free(saved);
			puts("VM: indexed final-flush failure accounting persisted in SQLite");
			check(fsync(fd) < 0 && errno == error && fsync(fd) < 0 && errno == EIO,
			      "indexed file sync reports the transport error and the frozen state");
			int clean = open_file(ROOT "/tail");

			check(fsync(clean) < 0 && errno == EIO && close(clean) == 0,
			      "a clean indexed file sees the mount-wide error latch");
			check(fsync(root) < 0 && errno == EIO && syncfs(root) < 0 && errno == EIO &&
			      ioctl(root, FIFREEZE, 0) < 0 && errno == EIO,
			      "indexed directory sync, volume sync and freeze reject uncertain publication");
			check(pwrite(fd, "retry", 5, 0) < 0 && errno == EIO &&
			      mkdir(ROOT "/frozen-dir", 0700) < 0 && errno == EIO &&
			      access(ROOT "/frozen-dir", F_OK) < 0 && errno == ENOENT,
			      "uncertain indexed write blocks further data and namespace publication");
		} else if (write_fault) {
			check(fsync(fd) == 0 && fsync(root) == 0 && syncfs(root) == 0,
			      "indexed preflush failure leaves the committed generation healthy");
		}
	} else if (write_fault) {
		check(operation == 8 && fsync(fd) == 0 &&
		      report_metric(root, STATS_XATTR, "sequence") == 1 &&
		      pread(fd, edges, sizeof(edges), 2 * CHUNK - 4) == sizeof(edges) &&
		      !memcmp(edges, "new-data", sizeof(edges)), "sync indexed write before abrupt stop");
	} else {
		check(operation == 0 && fsync(fd) == 0,
		      "sync indexed punch across both partial edges before abrupt stop");
		/* One edge payload, copied extent leaf and branch, inode, slot. */
		unsigned long long submitted = io_metric(root, "write_windows") - windows;

		check(submitted <= 4, "indexed punch batches copied extent metadata");
		printf("VM: branched indexed hole punch used %llu write windows\n", submitted);
		check(pread(fd, edges, sizeof(edges), CHUNK - 8) == sizeof(edges) &&
		      !memcmp(edges, "AAAA\0\0\0\0", sizeof(edges)) &&
		      pread(fd, edges, sizeof(edges), 2 * CHUNK) == sizeof(edges) &&
		      !memcmp(edges, "\0\0\0\0CCCC", sizeof(edges)),
		      "indexed punch preserves bytes on both sides");
	}
	close(root);
	puts("COMPRESSFS_INDEXED_PUNCH_CUT");
	for (;;)
		pause();
}

static void raw_powercut(bool recovered, bool indexed)
{
	unsigned char *expected = malloc(CHUNK);
	int fd, root;
	const char *device;

	check(expected != NULL, "allocate cold-write power-cut payload");
	memset(expected, 'H', CHUNK);
	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "cold-write power-cut devtmpfs");
	load("/compressfs.ko", "");
	device = probe_device();
	if (!recovered) {
		const char *format = indexed ? "--indexed" : "--paged";
		const char *source = indexed ? "/tree" : "/sample";

		expect_format_device_at(device, format, source, NULL, NULL, 0);
		expect_format_device_at(device, format, source, NULL, NULL, 1);
	}
	check(mount(device, ROOT, "compressfs", 0,
		    recovered ? "verify_allocations,recompress=1" : "verify_allocations,recompress=60") == 0,
	      "mount cold-write NVMe power-cut fixture");
	root = open_file(ROOT);
	fd = open(ROOT "/sample", O_RDWR | (indexed && !recovered ? O_DSYNC : 0));
	check(fd >= 0, "open cold-write NVMe power-cut inode");
	if (!recovered) {
		check_window(fd, (const unsigned char *)"seed", 4, 0, 4);
		check(pwrite(fd, expected, CHUNK, 0) == CHUNK &&
		      (indexed || fsync(fd) == 0) &&
		      report_metric(fd, STATS_XATTR, "sequence") == 1 &&
		      report_metric(fd, STATS_XATTR, "raw_extents") == 1 &&
		      !io_metric(root, "encode_attempts") &&
		      io_metric(root, indexed ? "indexed_raw_deferrals" : "paged_raw_deferrals") == 1 &&
		      io_metric(root, indexed ? "indexed_raw_deferred_bytes" : "paged_raw_deferred_bytes") == CHUNK,
		      "account for a durable raw write before abrupt stop");
		puts(indexed ? "COMPRESSFS_INDEXED_RAW_CUT" : "COMPRESSFS_PAGED_RAW_CUT");
		for (;;)
			pause();
	}

	check(report_metric(fd, STATS_XATTR, "sequence") == 1 &&
	      report_metric(fd, STATS_XATTR, "raw_extents") == 1,
	      "fresh guest mounts the durable raw generation");
	for (int i = 0; i < 100 && !io_metric(root, "level10_commits"); i++)
		usleep(100000);
	check(io_metric(root, "level10_commits") == 1 &&
	      report_metric(fd, STATS_XATTR, "sequence") == 2 &&
	      report_metric(fd, STATS_XATTR, "zstd_extents") == 1,
	      "cold worker compresses the recovered raw generation");
	for (size_t offset = 0; offset < CHUNK; offset += 4096)
		check_window(fd, expected, CHUNK, offset, 4096);
	close(fd);
	close(root);
	free(expected);
	check(umount(ROOT) == 0, "unmount recompressed NVMe image");
	puts("VM: raw NVMe write survives abrupt stop and compresses after restart");
}

static void paged_flush_fault(bool final, bool slot, bool batch, bool truncate)
{
	char data[4];
	struct stat st;
	int fd, root, flush_error;
	bool frozen = final || slot;

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "paged flush devtmpfs");
	load("/compressfs.ko", "");
	check(mount(probe_device(), ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount paged image with injected flush fault");
	fd = open(ROOT "/sample", O_RDWR);
	root = open_file(ROOT);
	check(fd >= 0 && (truncate ? ftruncate(fd, 2) : pwrite(fd, "new!", 4, 0)) < 0,
	      "paged transaction returns its I/O error");
	flush_error = errno;
	check(flush_error == EIO || (getenv("compressfs_nvme") && flush_error == ENODATA),
	      "paged flush failure reports the expected transport error");
	check(fstat(fd, &st) == 0 && st.st_size == 3 &&
	      report_metric(fd, STATS_XATTR, "sequence") == 0 &&
	      pread(fd, data, sizeof(data), 0) == 3 && !memcmp(data, "old", 3),
	      "failed paged write leaves old size, generation, and bytes visible");
	check(io_metric(root, "flush_calls") == (final ? 2 : batch ? 0 : 1) &&
	      io_metric(root, "preflush_errors") == (!final && !slot && !batch) &&
	      io_metric(root, "write_errors") == (slot || batch) &&
	      io_metric(root, "final_flush_errors") == final,
	      "paged write failed at the requested flush stage");
	check(report_metric(root, STATS_XATTR, "frozen") == frozen &&
	      report_metric(root, STATS_XATTR, "checkpoint_error_stage") == (final ? 6 : slot ? 5 : 0) &&
	      report_metric(root, STATS_XATTR, "checkpoint_error") == (unsigned int)(frozen ? flush_error : 0) &&
	      (report_metric(root, STATS_XATTR, "allocatable_data_bytes") > 0) == !frozen,
	      "paged health accounting marks only uncertain publication as frozen");
	if (frozen) {
		check(pwrite(fd, "again", 5, 0) < 0 && errno == EIO &&
		      syncfs(root) < 0 && errno == EIO &&
		      fsync(fd) < 0 && errno == flush_error,
		      "uncertain paged publication blocks writes and reports sync errors");
		check(fsync(fd) < 0 && errno == EIO,
		      "later fsync still reports an uncertain paged checkpoint");
	} else if (batch) {
		check(fsync(fd) == 0, "a failed batch leaves the committed file healthy");
		check(syncfs(root) < 0 && errno == EIO && syncfs(root) == 0,
		      "syncfs reports the backing write error once");
	} else {
		check(fsync(fd) == 0 && syncfs(root) == 0,
		      "paged preflush failure leaves prior publication healthy");
	}
	puts("COMPRESSFS_PAGED_FLUSH_CUT");
	for (;;)
		pause();
}

static void paged_namespace_fault(bool create)
{
	int root, fd;
	char data[3];

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "paged namespace devtmpfs");
	load("/compressfs.ko", "");
	check(mount(probe_device(), ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount paged namespace fault fixture");
	root = open_file(ROOT);
	if (create) {
		check(open(ROOT "/created", O_CREAT | O_EXCL | O_RDWR, 0644) < 0 && errno == EIO,
		      "paged create returns final flush error");
		check(access(ROOT "/created", F_OK) < 0 && errno == ENOENT,
		      "failed paged create publishes no dentry");
		check(io_metric(root, "final_flush_errors") == 1 && fsync(root) < 0 && errno == EIO,
		      "uncertain paged create freezes the live namespace");
	} else {
		fd = open_file(ROOT "/sample");
		check(rename(ROOT "/sample", ROOT "/renamed") < 0 && errno == EIO &&
		      access(ROOT "/renamed", F_OK) < 0 && errno == ENOENT &&
		      access(ROOT "/sample", F_OK) == 0 &&
		      pread(fd, data, sizeof(data), 0) == sizeof(data) && !memcmp(data, "old", sizeof(data)),
		      "failed paged rename preserves the live name and open descriptor");
		check(fsync(root) < 0 && errno == EIO && io_metric(root, "final_flush_errors") == 1,
		      "uncertain paged rename freezes the live namespace");
	}
	check(report_metric(root, STATS_XATTR, "sequence") == 0,
	      "failed namespace publication keeps the live generation");
	puts("COMPRESSFS_PAGED_FLUSH_CUT");
	for (;;)
		pause();
}

static void paged_flush_recovered(const char *mode)
{
	bool renamed = !strcmp(mode, "paged-recovered-renamed");
	bool empty = !strcmp(mode, "paged-recovered-empty");
	bool written = !strcmp(mode, "paged-recovered-new");
	bool created = !strcmp(mode, "paged-recovered-created");
	const char *expected = empty || created ? "" : written ? "new!" : "old";
	const char *path = empty || created ? ROOT "/created" :
			   renamed ? ROOT "/renamed" : ROOT "/sample";
	const char *device;
	size_t count = strlen(expected);
	uint64_t sequence = renamed || written || created;
	char data[5];
	int fd;

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "paged recovery devtmpfs");
	load("/compressfs.ko", "");
	device = probe_device();
	check(mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "verify recovered paged checkpoint on a fresh mount");
	if (empty) {
		list(ROOT, 1 | 2);
		check(access(ROOT "/created", F_OK) < 0 && errno == ENOENT,
		      "failed create remains absent after restart");
	} else {
		fd = open_file(path);
		check(report_metric(fd, STATS_XATTR, "sequence") == sequence &&
		      pread(fd, data, sizeof(data), 0) == (ssize_t)count &&
		      !memcmp(data, expected, count), "recovery mounts the complete fsck-verified generation");
		if (renamed)
			check(access(ROOT "/sample", F_OK) < 0 && errno == ENOENT,
			      "recovered rename has exactly one visible name");
		close(fd);
	}
	check(umount(ROOT) == 0, "unmount recovered paged image");
	check(mount(device, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "reopen recovered paged image for writing");
	fd = open(path, empty ? O_CREAT | O_EXCL | O_RDWR : O_RDWR, 0644);
	check(fd >= 0 && pwrite(fd, "R", 1, count) == 1 && fsync(fd) == 0 &&
	      report_metric(fd, STATS_XATTR, "sequence") == sequence + 1 + empty &&
	      pread(fd, data, sizeof(data), 0) == (ssize_t)count + 1 &&
	      !memcmp(data, expected, count) && data[count] == 'R',
	      "publish another paged generation after abrupt-stop recovery");
	close(fd);
	int root = open_file(ROOT);
	check(report_metric(root, STATS_XATTR, "checkpoint_roots") == 2 &&
	      !report_metric(root, STATS_XATTR, "frozen") &&
	      !report_metric(root, STATS_XATTR, "checkpoint_error"),
	      "resumed publication reports a healthy retained pair");
	close(root);
	check(umount(ROOT) == 0, "unmount recovered paged writer");
	puts("VM: verified and resumed writes on the recovered paged generation");
}

static const char powercut_suffix[] = "native checkpoint before abrupt VM stop";

static void verify_powercut_mount(const char *mode)
{
	bool published = !strcmp(mode, "recovered-published");
	bool wide = getenv("compressfs_fault_v4") != NULL;
	size_t size = published ? CHUNK + sizeof(powercut_suffix) - 1 : 0;
	unsigned char *expected = malloc(CHUNK + sizeof(powercut_suffix));
	const char *device;
	struct stat st;

	check(expected != NULL, "allocate expected restart payload");
	memset(expected, 'Z', CHUNK);
	memcpy(expected + CHUNK, powercut_suffix, sizeof(powercut_suffix) - 1);
	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "restart devtmpfs");
	load("/compressfs.ko", "");
	device = probe_device();
	check(mount(device, ROOT, "compressfs", MS_RDONLY, NULL) == 0,
	      "mount recovered NVMe checkpoint");
	int fd = open_file(ROOT "/sample");
	struct space_stats recovered = space_stats(fd);

	check(fstat(fd, &st) == 0 && st.st_size == (off_t)size &&
	      recovered.format == (wide ? 4U : 2U) &&
	      recovered.sequence == (unsigned int)(published + wide),
	      "restart selects the verified checkpoint");
	if (wide) {
		int bulk = open_file(ROOT "/bulk");
		unsigned char tail;

		check(fstat(bulk, &st) == 0 && st.st_size == 4096LL * CHUNK + 1 &&
		      pread(bulk, &tail, 1, 4096LL * CHUNK) == 1 && tail == 4096 % 251,
		      "verify the last extent in the recovered wide table");
		close(bulk);
	}
	for (size_t offset = 0; offset <= size; offset += 4096)
		check_window(fd, expected, size, offset, 4096);
	close(fd);
	check(umount(ROOT) == 0, "unmount recovered NVMe checkpoint");
	check(mount(device, ROOT, "compressfs", 0, "writeback") == 0,
	      "mount recovered NVMe checkpoint writable");
	fd = open(ROOT "/sample", O_WRONLY | O_APPEND);
	check(fd >= 0 && write(fd, "R", 1) == 1 && fsync(fd) == 0,
	      "publish a deferred append after restarting");
	close(fd);
	check(umount(ROOT) == 0, "unmount post-recovery checkpoint");
	check(mount(device, ROOT, "compressfs", MS_RDONLY, NULL) == 0,
	      "reopen checkpoint after post-recovery append");
	fd = open_file(ROOT "/sample");
	expected[size++] = 'R';
	check(fstat(fd, &st) == 0 && st.st_size == (off_t)size &&
	      space_stats(fd).sequence == 1U + published + wide, "post-recovery append advances the checkpoint");
	for (size_t offset = 0; offset < size; offset += 4096)
		check_window(fd, expected, size, offset, 4096);
	close(fd);
	check(umount(ROOT) == 0, "unmount verified post-recovery append");
	free(expected);
	puts("COMPRESSFS_NVME_RECOVERY_MOUNT_PASS");
}

static void powercut(int inject_error, int reclaim_error, int failed_flush, bool synchronous)
{
	int fd;
	const char *device;
	const size_t size = CHUNK + sizeof(powercut_suffix) - 1;
	char *payload = malloc(size);

	check(payload != NULL, "durability payload allocation");
	memset(payload, 0x5a, CHUNK);
	memcpy(payload + CHUNK, powercut_suffix, sizeof(powercut_suffix) - 1);

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "power-cut devtmpfs");
	load("/compressfs.ko", "");
	device = probe_device();
	check(mount(device, ROOT, "compressfs", 0,
		    (inject_error || synchronous) ? "writeback" : "writeback,recompress=1") == 0,
	      "power-cut drive mount");
	fd = open(ROOT "/sample", O_RDWR | (synchronous ? O_SYNC : 0));
	check(fd >= 0, "power-cut file open");
	if (synchronous) {
		struct stat st;
		struct space_stats stats;
		char byte;
		int root = open_file(ROOT);
		int flush_error;

		check(write(fd, payload, size) < 0, "O_SYNC reports final flush failure");
		flush_error = errno;
		check(flush_error == EIO || (getenv("compressfs_nvme") && flush_error == ENODATA),
		      "O_SYNC reports the expected transport error");
		stats = space_stats(fd);
		check(stats.sequence == 0 && !stats.logical && !stats.pending && stats.frozen,
		      "failed synchronous write leaves the old checkpoint visible");
		check(fstat(fd, &st) == 0 && st.st_size == 0 && pread(fd, &byte, 1, 0) == 0 &&
		      lseek(fd, 0, SEEK_CUR) == 0, "failed O_SYNC preserves size, data, and file offset");
		check(report_metric(root, STATS_XATTR, "checkpoint_error_stage") == 6 &&
		      report_metric(root, STATS_XATTR, "checkpoint_error") == (unsigned int)flush_error &&
		      io_metric(root, "flush_calls") == 2 && io_metric(root, "flush_errors") == 1,
		      "synchronous failure is in the final device flush");
		check(syncfs(root) < 0 && errno == EIO, "syncfs sees the frozen checkpoint");
		check(fsync(fd) < 0 && errno == flush_error, "fsync reports the original flush error");
		check(fsync(fd) < 0 && errno == EIO, "later fsync still sees the frozen checkpoint");
		int clean = open_file(ROOT "/clean");

		check(fsync(clean) < 0 && errno == EIO, "clean file sync sees frozen synchronous checkpoint");
		close(clean);
		puts("COMPRESSFS_CUT_AFTER_WRITEBACK_ERROR");
		for (;;)
			pause();
	}
	check(write(fd, payload, size) == (ssize_t)size, "multi-chunk power-cut write");
	if (inject_error) {
		check(fsync(fd) < 0, "file fsync observes deferred publication failure");
		int device_error = errno;
		int root = open_file(ROOT);

		check(device_error == EIO ||
		      (failed_flush && getenv("compressfs_nvme") && device_error == ENODATA),
		      "transport reports an expected checkpoint error");
		check(syncfs(root) < 0 && errno == EIO,
		      "syncfs reports failed filesystem publication");
		printf("VM: file fsync waited %llu ns for the failed checkpoint\n",
		       io_metric(root, "writeback_fsync_wait_ns"));
		check(fsync(fd) < 0 && errno == EIO, "frozen checkpoint stays failed");
		int clean = open_file(ROOT "/clean");

		check(fsync(clean) < 0 && errno == EIO && fsync(root) < 0 && errno == EIO,
		      "clean file and directory sync see frozen deferred checkpoint");
		close(clean);
		struct space_stats stats = space_stats(fd);

		check(stats.format == (getenv("compressfs_fault_v4") ? 4U : 2U) &&
		      stats.sequence == (getenv("compressfs_fault_v4") ? 1U : 0U) && !stats.logical &&
		      !stats.stored && stats.pending && stats.frozen,
		      "frozen accounting retains durable checkpoint");
		uint64_t stage = report_metric(root, STATS_XATTR, "checkpoint_error_stage");
		check(ioctl(root, FIFREEZE, 0) < 0 && errno == EIO,
		      "freeze refuses an uncertain checkpoint");
		check(io_metric(root, "file_prepare_calls") == 1 &&
		      io_metric(root, "checkpoint_io_calls") == 1 &&
		      io_metric(root, "writeback_starts") == 1 &&
		      io_metric(root, "writeback_queue_ns") > 0,
		      "account for deferred preparation and failed publication");

		check(report_metric(root, STATS_XATTR, "checkpoint_error") == (unsigned int)device_error,
		      "checkpoint diagnostics retain the original errno");
		check(failed_flush ? stage == (failed_flush == 1 ? 4 : 6) :
				     (stage == 2 || stage == 5),
		      "checkpoint diagnostics identify the failing stage");
		if (failed_flush)
			check(io_metric(root, "flush_calls") == (unsigned int)failed_flush &&
			      io_metric(root, "flush_errors") == 1 &&
			      io_metric(root, "preflush_ns") > 0 &&
			      (io_metric(root, "final_flush_ns") > 0) == (failed_flush == 2) &&
			      io_metric(root, "preflush_errors") == (unsigned int)(failed_flush == 1) &&
			      io_metric(root, "final_flush_errors") == (unsigned int)(failed_flush == 2) &&
			      io_metric(root, "write_errors") == 0,
			      "expected checkpoint flush failed after successful writes");
		else
			check(io_metric(root, "write_errors") > 0, "write failure counted");
		check(report_metric(root, STATS_XATTR, "pending_reserved_bytes") == CHUNK + 4096 &&
		      !report_metric(root, STATS_XATTR, "retained_only_bytes"),
		      "frozen pending payloads remain reserved");
		struct fiemap *map = calloc(1, sizeof(*map) + 2 * sizeof(struct fiemap_extent));
		check(map != NULL, "allocate deferred FIEMAP test");
		map->fm_length = UINT64_MAX;
		map->fm_extent_count = 2;
		check(ioctl(fd, FS_IOC_FIEMAP, map) == 0 && map->fm_mapped_extents == 2 &&
		      map->fm_extents[0].fe_physical == 0 && map->fm_extents[1].fe_physical == 0 &&
		      (map->fm_extents[0].fe_flags & FIEMAP_EXTENT_DELALLOC) &&
		      (map->fm_extents[1].fe_flags & FIEMAP_EXTENT_UNKNOWN),
		      "FIEMAP reports frozen deferred mappings without physical addresses");
		map->fm_flags = FIEMAP_FLAG_SYNC;
		check(ioctl(fd, FS_IOC_FIEMAP, map) < 0 && errno == EIO,
		      "FIEMAP sync propagates the frozen publication error");
		free(map);
		check(report_metric(root, STATS_XATTR, "free_data_bytes") > 0 &&
		      !report_metric(root, STATS_XATTR, "allocatable_data_bytes"),
		      "frozen mount exposes capacity without advertising write space");
		close(root);
		check(pwrite(fd, "x", 1, 0) < 0 && errno == EIO, "frozen mount rejects writes");
		check_window(fd, (const unsigned char *)payload, size, 0, 4096);
		check_window(fd, (const unsigned char *)payload, size, CHUNK - 2, 64);
		check(lseek(fd, CHUNK, SEEK_DATA) == CHUNK &&
		      lseek(fd, 0, SEEK_HOLE) == (off_t)size,
		      "failed writeback retains the same sparse seek view");
		if (!failed_flush) {
			char byte;

			close(fd);
			check(mount(NULL, ROOT, "compressfs", MS_REMOUNT | MS_RDONLY, NULL) < 0 &&
			      errno == EIO, "read-only remount reports failed writeback");
			check(umount(ROOT) == 0, "failed writeback unmount");
			check(syscall(SYS_delete_module, "compressfs", O_NONBLOCK) == 0,
			      "unload after discarding failed writeback");
			load("/compressfs.ko", "");
			check(mount(device, ROOT, "compressfs", MS_RDONLY, NULL) == 0,
			      "reopen previous checkpoint after failed writeback");
			fd = open_file(ROOT "/sample");
			check(space_stats(fd).sequence == 0 && pread(fd, &byte, 1, 0) == 0,
			      "discarded overlay stays absent after reload");
			close(fd);
			check(umount(ROOT) == 0, "unmount recovered checkpoint");
		}
		puts("COMPRESSFS_CUT_AFTER_WRITEBACK_ERROR");
	} else {
		struct stat st;
		int root = open_file(ROOT);

		check(fsync(fd) == 0, "power-cut fsync");
		if (reclaim_error) {
			struct space_stats stats;

			for (int i = 0; i < 80; i++) {
				stats = space_stats(fd);
				if (stats.frozen)
					break;
				usleep(100000);
			}
			check(stats.frozen && stats.sequence == 2 && !stats.pending &&
			      stats.zstd == 1 && stats.raw == 1,
			      "reclaim failure preserves published compressed checkpoint");
			check(report_metric(root, STATS_XATTR, "checkpoint_error") == EIO &&
			      report_metric(root, STATS_XATTR, "checkpoint_error_stage") == 3 &&
			      !io_metric(root, "recompress_reclaims") &&
			      io_metric(root, "write_errors") > 0 &&
			      io_metric(root, "recompress_errors") == 1 &&
			      report_metric(root, STATS_XATTR, "retained_only_bytes") == CHUNK,
			      "failed reclamation leaves the raw allocation pinned");
			check(fsync(fd) < 0 && errno == EIO, "reclaim fault requires offline recovery");
			for (size_t offset = 0; offset < size; offset += 4096)
				check_window(fd, (const unsigned char *)payload, size, offset, 4096);
			puts("COMPRESSFS_CUT_AFTER_RECLAIM_ERROR");
			for (;;)
				pause();
		}
		for (int i = 0; i < 80; i++) {
			check(fstat(fd, &st) == 0, "poll encoded recovery extent");
			if (st.st_blocks == 16 && io_metric(root, "recompress_reclaims"))
				break;
			usleep(100000);
		}
		check(st.st_blocks == 16, "kernel encoded the recovery extent");
		check(io_metric(root, "recompress_reclaims") == 1,
		      "kernel rotated the recompression checkpoint before abrupt stop");
		close(root);
		check(fsync(fd) == 0, "power-cut fsync after encoding");
		puts("COMPRESSFS_CUT_AFTER_FSYNC");
	}
	for (;;)
		pause();
}

static void trace_setting(const char *path, const char *value)
{
	int fd = open(path, O_WRONLY | O_TRUNC);

	check(fd >= 0 && write(fd, value, strlen(value)) == (ssize_t)strlen(value), path);
	close(fd);
}

static void verify_block_requests(dev_t device, int writing)
{
	const unsigned long long first_sector = 794624 / 512;
	const unsigned int payload_sectors = (writing ? 2 * CHUNK : CHUNK) / 512;
	unsigned int requests = 0, sectors = 0, largest = 0;
	unsigned int flushes = 0;
	int checkpoint = 0;
	FILE *trace = fopen("/trace/trace", "r");
	size_t capacity = 0;
	char *line = NULL;

	check(trace != NULL, "open block trace");
	while (getline(&line, &capacity, trace) > 0) {
		const char *event = strstr(line, "block_rq_issue:");
		unsigned int maj, min, bytes, count;
		unsigned long long start;
		char rw[16];

		if (!event || sscanf(event, "block_rq_issue: %u,%u %15s %u () %llu + %u",
				     &maj, &min, rw, &bytes, &start, &count) != 6)
			continue;
		if (makedev(maj, min) != device)
			continue;
		if (writing && strchr(rw, 'F')) {
			flushes++;
			continue;
		}
		if (writing && rw[0] == 'W' && start == 8) {
			check(sectors == payload_sectors && flushes == 1, "payload and preflush precede checkpoint");
			checkpoint = 1;
		}
		if (rw[0] != (writing ? 'W' : 'R') ||
		    start < first_sector || start >= first_sector + payload_sectors)
			continue;
		requests++;
		sectors += count;
		if (count > largest)
			largest = count;
	}
	check(!ferror(trace), "read block trace");
	free(line);
	fclose(trace);
	printf("VM: %u KiB %s payload used %u requests (%u sectors total, largest %u)\n",
	       payload_sectors / 2, writing ? "written" : "cold", requests, sectors, largest);
	check(sectors == payload_sectors && requests && largest > 8, "adjacent requests merged");
	if (writing) {
		check(largest > CHUNK / 512, "request spans adjacent compressed-chunk slots");
		check(checkpoint && flushes == 2, "checkpoint followed by completion flush");
	}
}

static uint64_t monotonic_ns(void)
{
	struct timespec now;

	check(clock_gettime(CLOCK_MONOTONIC, &now) == 0, "read monotonic clock");
	return (uint64_t)now.tv_sec * 1000000000 + now.tv_nsec;
}

static unsigned int verify_read_overlap(dev_t device, unsigned long long sectors, bool concurrent)
{
	FILE *trace = fopen("/trace/trace", "r");
	unsigned long long issued = 0, completed = 0, peak = 0;
	unsigned int requests = 0, overlapping = 0, largest = 0;
	unsigned int commands = 0, queues = 0;
	unsigned int *queue_reads = calloc(UINT16_MAX + 1U, sizeof(*queue_reads));
	size_t capacity = 0;
	char *line = NULL;

	check(trace != NULL, "open NVMe request trace");
	check(queue_reads != NULL, "allocate NVMe queue counters");
	while (getline(&line, &capacity, trace) > 0) {
		const char *command = strstr(line, "nvme_setup_cmd: nvme0:");
		const char *event = strstr(line, "block_rq_issue:");
		bool issue = event != NULL;
		unsigned int maj, min, count;
		unsigned long long start;
		char rw[16];
		int parsed;

		/* The runner attaches one namespace to controller nvme0. */
		if (command && strstr(command, ", nsid=1,") &&
		    strstr(command, "cmd=(nvme_cmd_read ")) {
			const char *qid = strstr(command, "qid=");
			unsigned int queue = 0;

			check(qid && sscanf(qid, "qid=%u", &queue) == 1 &&
			      queue && queue <= UINT16_MAX, "parse NVMe read queue ID");
			queue_reads[queue]++;
			commands++;
			continue;
		}
		if (issue)
			parsed = sscanf(event, "block_rq_issue: %u,%u %15s %*u () %llu + %u",
					&maj, &min, rw, &start, &count);
		else {
			event = strstr(line, "block_rq_complete:");
			if (!event)
				continue;
			parsed = sscanf(event, "block_rq_complete: %u,%u %15s () %llu + %u",
					&maj, &min, rw, &start, &count);
		}
		if (parsed != 5 || makedev(maj, min) != device || rw[0] != 'R')
			continue;
		/* A completion event can cover only part of a request. */
		if (issue) {
			requests++;
			if (count > largest)
				largest = count;
			overlapping += issued > completed;
			issued += count;
			if (issued - completed > peak)
				peak = issued - completed;
		} else {
			completed += count;
			check(completed <= issued, "NVMe completions follow request issue");
		}
	}
	check(!ferror(trace), "read NVMe request trace");
	free(line);
	fclose(trace);
	check(requests && issued == completed && completed == sectors,
	      "NVMe trace covers all sectors reported by device");
	check(!concurrent || overlapping, "concurrent cold NVMe requests overlap");
	check(commands == requests, "NVMe commands account for all traced block reads");
	for (unsigned int queue = 1; queue <= UINT16_MAX; queue++) {
		if (!queue_reads[queue])
			continue;
		printf("VM: NVMe submission queue %u carried %u read commands\n",
		       queue, queue_reads[queue]);
		queues++;
	}
	free(queue_reads);
	printf("VM: %u NVMe submission queues carried reads\n", queues);
	printf("VM: %u NVMe read requests, %u issued before earlier reads drained, "
	       "%llu peak bytes in flight, %llu bytes in largest request\n",
	       requests, overlapping, peak * 512, (unsigned long long)largest * 512);
	return requests;
}

enum { NVME_FILES = 4, NVME_SAMPLES_PER_FILE = 64, NVME_WRITERS = 2, NVME_WRITES = 32 };

struct io_interval {
	uint64_t start, end;
};

struct nvme_samples {
	uint64_t latencies[NVME_FILES * NVME_SAMPLES_PER_FILE];
	struct io_interval reads[NVME_FILES * NVME_SAMPLES_PER_FILE];
	struct io_interval syncs[NVME_FILES * NVME_SAMPLES_PER_FILE];
	struct io_interval writes[NVME_WRITERS][NVME_WRITES];
};

static void sample_nvme_file(int file, int first_chunk, uint64_t *latencies,
			     struct io_interval *intervals, struct io_interval *syncs, bool nowait)
{
	char path[64];
	unsigned char bytes[4096];
	struct iovec iov = { .iov_base = bytes, .iov_len = sizeof(bytes) };
	int fd, sync_fd = -1;

	snprintf(path, sizeof(path), ROOT "/file%d", file);
	fd = open_file(path);
	if (syncs)
		sync_fd = getenv("compressfs_clean_dir_fsync") ? open_file(ROOT) : fd;
	check(posix_fadvise(fd, 0, 0, POSIX_FADV_RANDOM) == 0, "disable speculative NVMe reads");
	for (int i = 0; i < NVME_SAMPLES_PER_FILE; i++) {
		int chunk = first_chunk + (i * 17) % NVME_SAMPLES_PER_FILE;

		uint64_t start = monotonic_ns();
		off_t offset = (off_t)chunk * CHUNK;
		ssize_t copied = nowait ? preadv2(fd, &iov, 1, offset, RWF_NOWAIT) :
					  pread(fd, bytes, sizeof(bytes), offset);

		uint64_t end = monotonic_ns();

		latencies[i] = end - start;
		if (intervals)
			intervals[i] = (struct io_interval){start, end};
		check(copied == sizeof(bytes), "read one sampled page per NVMe chunk");
		for (size_t j = 0; j < sizeof(bytes); j++)
			check(bytes[j] == file * 32 + chunk, "verify NVMe page");
		if (syncs) {
			start = monotonic_ns();
			check(fsync(sync_fd) == 0, "sync an unrelated clean indexed inode");
			syncs[i] = (struct io_interval){start, monotonic_ns()};
		}
	}
	if (sync_fd >= 0 && sync_fd != fd)
		close(sync_fd);
	close(fd);
}

static int compare_latency(const void *left, const void *right)
{
	uint64_t a = *(const uint64_t *)left;
	uint64_t b = *(const uint64_t *)right;

	return (a > b) - (a < b);
}

static void indexed_foreground_latency(const char *device)
{
	enum { SAMPLES = 4096 };
	bool paced = !strcmp(getenv("compressfs_indexed_write_latency"), "paced");
	uint64_t *latency = malloc(SAMPLES * sizeof(*latency));
	unsigned char data[8192], actual[4096];
	int root = open_file(ROOT);
	int hot = open(ROOT "/work/latency-hot", O_CREAT | O_EXCL | O_RDWR, 0600);
	int cold = open(ROOT "/work/latency-cold", O_CREAT | O_EXCL | O_RDWR, 0600);

	check(latency && hot >= 0 && cold >= 0, "prepare indexed foreground latency files");
	memset(data, 'H', sizeof(data));
	check(pwrite(hot, data, sizeof(actual), 0) == sizeof(actual) &&
	      mount(device, ROOT, "compressfs", MS_REMOUNT, "recompress=1") == 0,
	      "initialize the hot block and enable cold compression for setup");
	memset(data, 'C', sizeof(data));
	check(pwrite(cold, data, sizeof(data), 0) == sizeof(data) &&
	      report_metric(cold, STATS_XATTR, "raw_extents") == 1 &&
	      mount(device, ROOT, "compressfs", MS_REMOUNT, "recompress=0") == 0,
	      "leave a compressible cold extent waiting for the latency probe");
	uint64_t initial_commits = io_metric(root, "level10_commits");

	for (int enabled = 0; enabled <= 1; enabled++) {
		if (enabled)
			check(mount(device, ROOT, "compressfs", MS_REMOUNT, "recompress=1") == 0,
			      "enable background recompression for the second latency pass");
		uint64_t deferrals = io_metric(root, "recompress_foreground_deferrals");
		uint64_t yields = io_metric(root, "recompress_scan_yields");
		uint64_t busy = io_metric(root, "recompress_busy");
		uint64_t commits = io_metric(root, "level10_commits");
		uint64_t started = monotonic_ns();

		for (int sample = 0; sample < SAMPLES; sample++) {
			data[0] = (unsigned char)sample;
			uint64_t start = monotonic_ns();
			ssize_t written = pwrite(hot, data, sizeof(actual), 0);

			latency[sample] = monotonic_ns() - start;
			check(written == sizeof(actual), "write the indexed hot block");
			if (paced && sample + 1 < SAMPLES)
				usleep(2000);
		}
		uint64_t elapsed = monotonic_ns() - started;
		unsigned long long deferred = io_metric(root, "recompress_foreground_deferrals") - deferrals;
		unsigned long long yielded = io_metric(root, "recompress_scan_yields") - yields;
		unsigned long long blocked = io_metric(root, "recompress_busy") - busy;
		unsigned long long published = io_metric(root, "level10_commits") - commits;

		check(fsync(hot) == 0 && pread(hot, actual, sizeof(actual), 0) == sizeof(actual) &&
		      !memcmp(actual, data, sizeof(actual)), "verify final bytes from latency pass");
		qsort(latency, SAMPLES, sizeof(*latency), compare_latency);
		printf("VM: indexed %s foreground pwrite with recompression %s: %u samples in %llu ms, "
		       "p50 %llu ns, p95 %llu ns, p99 %llu ns, busy %llu, "
		       "foreground deferrals %llu, scan yields %llu, level10 commits %llu\n",
		       paced ? "paced" : "burst", enabled ? "enabled" : "disabled", SAMPLES,
		       (unsigned long long)(elapsed / 1000000),
		       (unsigned long long)latency[(SAMPLES * 50 + 99) / 100 - 1],
		       (unsigned long long)latency[(SAMPLES * 95 + 99) / 100 - 1],
		       (unsigned long long)latency[(SAMPLES * 99 + 99) / 100 - 1],
		       blocked, deferred, yielded, published);
		if (enabled && paced)
			check(published > 0, "measure paced writes with a background commit during the pass");
	}
	for (int attempt = 0; attempt < 100 &&
	     !report_metric(cold, STATS_XATTR, "zstd_extents"); attempt++)
		usleep(100000);
	check(report_metric(cold, STATS_XATTR, "zstd_extents") == 1 &&
	      io_metric(root, "level10_commits") > initial_commits &&
	      mount(device, ROOT, "compressfs", MS_REMOUNT, "recompress=0") == 0,
	      "verify the queued extent recompressed and pause the worker");
	close(cold);
	close(hot);
	close(root);
	free(latency);
}

static unsigned long long nvme_sectors_read(void)
{
	unsigned long long reads, merged, sectors;
	FILE *stats = fopen("/sys/block/nvme0n1/stat", "r");

	check(stats != NULL, "open NVMe block statistics");
	check(fscanf(stats, "%llu %llu %llu", &reads, &merged, &sectors) == 3,
	      "read NVMe block statistics");
	fclose(stats);
	return sectors;
}

static void sample_resident_nvme_pages(int root, uint64_t *latencies)
{
	const size_t samples = NVME_FILES * NVME_SAMPLES_PER_FILE;
	unsigned long long read_sectors = nvme_sectors_read();
	unsigned long long windows = io_metric(root, "read_windows");
	unsigned long long user_bytes = io_metric(root, "read_iter_bytes");
	unsigned long long crc = io_metric(root, "payload_crc_calls");

	for (int nowait = 0; nowait <= 1; nowait++) {
		for (int i = 0; i < NVME_FILES; i++)
			sample_nvme_file(i, 0, latencies + i * NVME_SAMPLES_PER_FILE, NULL, NULL, nowait);
		qsort(latencies, samples, sizeof(*latencies), compare_latency);
		printf("VM: %zu resident NVMe pages %s, p50 %llu ns, p99 %llu ns\n",
		       samples, nowait ? "with RWF_NOWAIT" : "with ordinary buffered reads",
		       (unsigned long long)latencies[(samples + 1) / 2 - 1],
		       (unsigned long long)latencies[(99 * samples + 99) / 100 - 1]);
	}
	check(nvme_sectors_read() == read_sectors && io_metric(root, "read_windows") == windows &&
	      io_metric(root, "payload_crc_calls") == crc, "resident samples issue no backing reads");
	check(io_metric(root, "read_iter_bytes") - user_bytes == 2 * samples * 4096,
	      "account both ordinary and NOWAIT resident reads");
}

static void verify_contended_nvme_readahead(int root, int stride)
{
	unsigned long long skips = io_metric(root, "readahead_lock_skips");
	pid_t readers[NVME_FILES];
	int gate[2];

	check(pipe(gate) == 0, "create readahead start gate");
	for (int file = 0; file < NVME_FILES; file++) {
		readers[file] = fork();
		check(readers[file] >= 0, "fork readahead contender");
		if (!readers[file]) {
			char path[64], token;
			int fd;

			close(gate[1]);
			snprintf(path, sizeof(path), ROOT "/file%d", file);
			fd = open_file(path);
			check(posix_fadvise(fd, 0, 0, POSIX_FADV_RANDOM) == 0,
			      "isolate explicit readahead contenders");
			check(read(gate[0], &token, 1) == 0, "start readahead contender");
			close(gate[0]);
			for (int i = 0; i < NVME_SAMPLES_PER_FILE; i++) {
				int base = (NVME_FILES - file) % NVME_FILES;
				int chunk = base + stride * ((i + file) % (NVME_SAMPLES_PER_FILE / stride));
				off_t offset = (off_t)chunk * CHUNK;
				unsigned char data[4096];

				check(posix_fadvise(fd, offset, sizeof(data), POSIX_FADV_DONTNEED) == 0 &&
				      posix_fadvise(fd, offset, sizeof(data), POSIX_FADV_WILLNEED) == 0,
				      "request readahead into a shared decode workspace");
				check(pread(fd, data, sizeof(data), offset) == sizeof(data),
				      "demand read completes after speculative readahead");
				for (size_t byte = 0; byte < sizeof(data); byte++)
					check(data[byte] == file * 32 + chunk, "verify contended read payload");
			}
			close(fd);
			_exit(0);
		}
	}
	close(gate[0]);
	close(gate[1]);
	for (int file = 0; file < NVME_FILES; file++) {
		int status;

		check(waitpid(readers[file], &status, 0) == readers[file] &&
		      WIFEXITED(status) && !WEXITSTATUS(status), "join readahead contender");
	}
	skips = io_metric(root, "readahead_lock_skips") - skips;
	printf("VM: NVMe readahead at stride %d skipped %llu decode workspace acquisitions\n",
	       stride, skips);
}

static void compare_sequential_nvme_folios(const char *device, dev_t dev)
{
	const size_t size = 128 * CHUNK;
	const struct {
		unsigned int order;
		bool paired;
	} passes[] = {
		{ 0, false }, { 0, true },
		{ 1, true }, { 1, false },
		{ 2, true }, { 2, false }, { 2, false }, { 2, true },
		{ 2, false }, { 2, true }, { 2, true }, { 2, false },
		{ 1, false }, { 1, true },
		{ 0, true }, { 0, false },
	};
	unsigned char *data = malloc(size);
	unsigned int most_paired = 0, fewest_unpaired = 0;
	unsigned int expected_crc;
	uint32_t table[256];
	FILE *crc_file = fopen("/fixtures/nvme-file0.crc", "r");

	check(data != NULL, "allocate sequential NVMe output");
	check(crc_file && fscanf(crc_file, "%x", &expected_crc) == 1,
	      "read sequential NVMe reference CRC");
	fclose(crc_file);
	for (unsigned int i = 0; i < 256; i++) {
		uint32_t crc = i;

		for (int bit = 0; bit < 8; bit++)
			crc = (crc >> 1) ^ (0xedb88320u & -(crc & 1));
		table[i] = crc;
	}
	for (size_t pass = 0; pass < sizeof(passes) / sizeof(passes[0]); pass++) {
		unsigned int order = passes[pass].order;
		bool paired = passes[pass].paired;
		char options[64];
		unsigned long long sectors, large_folios;
		uint64_t start, elapsed;
		int block = open_file(device);

		check(ioctl(block, BLKFLSBUF, 0) == 0, "drop detached NVMe cache for folio comparison");
		close(block);
		snprintf(options, sizeof(options), "max_folio_order=%u%s", order,
			 paired ? ",pair_readahead" : "");
		check(mount(device, ROOT, "compressfs", MS_RDONLY, options) == 0,
		      "mount sequential NVMe fixture");
		int root = open_file(ROOT);
		int fd = open_file(ROOT "/file0");
		unsigned long long read_start = io_metric(root, "read_ns");
		unsigned long long windows_start = io_metric(root, "read_windows");

		sectors = nvme_sectors_read();
		trace_setting("/trace/trace", "\n");
		trace_setting("/trace/tracing_on", "1");
		start = monotonic_ns();
		for (size_t offset = 0; offset < size; offset += 16384)
			check(read(fd, data + offset, 16384) == 16384, "sequential NVMe file read");
		elapsed = monotonic_ns() - start;
		trace_setting("/trace/tracing_on", "0");
		sectors = nvme_sectors_read() - sectors;
		uint32_t crc = UINT32_MAX;

		for (size_t i = 0; i < size; i++)
			crc = (crc >> 8) ^ table[(crc ^ data[i]) & 0xff];
		check(~crc == expected_crc, "verify all sequential NVMe bytes against source CRC");
		large_folios = io_metric(root, "large_read_folios");
		check(io_metric(root, "max_folio_order") == order && (order || !large_folios),
		      "sequential NVMe folio cap is active");
		check(io_metric(root, "decode_attempts") == 128 && sectors * 512 >= size / 2,
		      "sequential NVMe pass decodes each cold chunk once");
		check(paired || (!io_metric(root, "readahead_pairs") && !io_metric(root, "readahead_pair_ns")),
		      "disabled paired readahead submits no pairs");
		printf("VM: sequential NVMe order %u, pairs %s, %llu large folios, %llu device bytes, %llu ns elapsed\n",
		       order, paired ? "on" : "off", large_folios, sectors * 512, (unsigned long long)elapsed);
		unsigned int requests = verify_read_overlap(dev, sectors, false);

		if (order == 2 && large_folios) {
			if (paired && requests > most_paired)
				most_paired = requests;
			if (!paired && (!fewest_unpaired || requests < fewest_unpaired))
				fewest_unpaired = requests;
		}
		printf("VM: sequential NVMe order %u, %llu backing pairs, %llu backing windows, %llu ns backing reads, "
		       "%llu ns payload checksums, %llu ns decoding\n",
		       order, io_metric(root, "readahead_pairs"), io_metric(root, "read_windows") - windows_start,
		       io_metric(root, "read_ns") - read_start, io_metric(root, "payload_crc_ns"),
		       io_metric(root, "decode_ns"));
		printf("VM: sequential NVMe order %u, %llu bytes in paired ranges, %llu ns submitting paired reads\n",
		       order, io_metric(root, "readahead_pair_bytes"), io_metric(root, "readahead_pair_ns"));
		close(fd);
		close(root);
		check(umount(ROOT) == 0, "unmount sequential NVMe fixture");
	}
	if (most_paired && fewest_unpaired) {
		check(most_paired <= fewest_unpaired, "paired wide readahead does not add requests");
		printf("VM: wide order-two request comparison, paired max %u, unpaired min %u\n",
		       most_paired, fewest_unpaired);
	}
	free(data);
}

static void fill_sustained_batch(unsigned char *buffer, size_t bytes,
				 uint64_t offset, unsigned int pass, const unsigned char *noise)
{
	for (size_t i = 0; i < bytes; i += 4096) {
		uint64_t sector = htole64((offset + i) / 4096);

		if (noise) {
			memcpy(buffer + i, noise + i % CHUNK, 4096);
			buffer[i + sizeof(sector)] = pass;
		} else {
			memset(buffer + i, pass, 4096);
		}
		memcpy(buffer + i, &sector, sizeof(sector));
	}
}

static void sustained_nvme_writes(const char *device, unsigned long mib)
{
	const size_t batch = 1024 * 1024;
	const char *pass_option = getenv("compressfs_sustained_passes");
	unsigned long passes = pass_option ? strtoul(pass_option, NULL, 10) : 2;
	unsigned long long overwrite_free = 0;
	bool pressure = getenv("compressfs_sustained_pressure") != NULL;
	const uint64_t length = (uint64_t)mib * batch;
	unsigned char *expected = malloc(batch);
	unsigned char *actual = malloc(batch);

	unsigned char *noise = pressure ? malloc(CHUNK) : NULL;

	check(passes >= 2 && passes <= 255, "validate sustained pass count");
	check(expected && actual && (!pressure || noise), "allocate sustained NVMe I/O buffers");
	if (noise) {
		uint32_t state = 0x6d2b79f5;

		for (size_t offset = 0; offset < CHUNK; offset += sizeof(state)) {
			state ^= state << 13;
			state ^= state >> 17;
			state ^= state << 5;
			uint32_t encoded = htole32(state);

			memcpy(noise + offset, &encoded, sizeof(encoded));
		}
	}
	for (unsigned int pass = 1; pass <= passes; pass++) {
		uint64_t start, elapsed;
		unsigned long long sequence, commits;
		struct stat st;
		int fd, root;

		check(mount(device, ROOT, "compressfs", 0, "verify_allocations") == 0,
		      "mount indexed NVMe for sustained writes");
		root = open_file(ROOT);
		sequence = report_metric(root, STATS_XATTR, "sequence");
		fd = open(ROOT "/writer", O_WRONLY);
		check(fd >= 0, "open sustained writer");
		start = monotonic_ns();
		for (uint64_t offset = 0; offset < length; offset += batch) {
			fill_sustained_batch(expected, batch, offset, pass, noise);
			check(pwrite(fd, expected, batch, offset) == (ssize_t)batch,
			      "write full sustained batch");
			check(fsync(fd) == 0, "sync sustained batch");
		}
		elapsed = monotonic_ns() - start;
		commits = report_metric(root, STATS_XATTR, "sequence") - sequence;
		check(commits == mib && io_metric(root, "indexed_write_commits") == mib &&
		      io_metric(root, "indexed_write_committed_bytes") == length,
		      "account one durable indexed publication per aligned 1 MiB batch");
		printf("VM: indexed NVMe %s %lu MiB with 1 MiB fsync cadence in %llu ns, "
		       "%llu checkpoints\n", pass == 1 ? "growth" : "overwrite", mib,
		       (unsigned long long)elapsed, commits);
		printf("VM: indexed NVMe transferred %llu backing bytes for %llu committed user bytes\n",
		       io_metric(root, "write_bytes"), (unsigned long long)length);
		if (pressure) {
			unsigned long long free_bytes = report_metric(root, STATS_XATTR, "free_data_bytes");
			unsigned long long reuses = io_metric(root, "indexed_claim_buffer_reuses");

			if (pass > 1 && mib == 256)
				check(reuses > 0, "reuse staged claim capacity during sustained overwrite");
			printf("VM: indexed NVMe pressure pass %u reused %llu claim buffers\n", pass, reuses);

			check(report_metric(fd, STATS_XATTR, "allocated_bytes") == length &&
			      free_bytes > 0 && free_bytes < 8 * batch,
			      "reach low free space with fully allocated raw data");
			if (pass == 2)
				overwrite_free = free_bytes;
			if (pass > 2)
				check(free_bytes == overwrite_free, "checkpoint rotation preserves allocatable space");
			printf("VM: indexed NVMe pressure pass %u left %llu allocatable bytes\n",
			       pass, free_bytes);
		}
		close(root);
		check(close(fd) == 0, "close sustained writer");
		check(umount(ROOT) == 0, "unmount after sustained writes");
		check(mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
		      "remount sustained volume read-only");
		fd = open_file(ROOT "/writer");
		check(fstat(fd, &st) == 0 && (uint64_t)st.st_size == length,
		      "sustained file size after remount");
		check(report_metric(fd, STATS_XATTR, "mapped_bytes") == length,
		      "sustained file has no sparse holes");
		for (uint64_t offset = 0; offset < length; offset += batch) {
			fill_sustained_batch(expected, batch, offset, pass, noise);
			check(pread(fd, actual, batch, offset) == (ssize_t)batch &&
			      !memcmp(expected, actual, batch), "verify sustained batch after remount");
		}
		close(fd);
		check(umount(ROOT) == 0, "unmount verified sustained volume");
	}
	free(noise);
	free(actual);
	free(expected);
}

static size_t nvme_writer_overlap(const struct io_interval *calls, size_t count,
				  const struct nvme_samples *timing)
{
	size_t overlap = 0;

	for (size_t i = 0; i < count; i++) {
		bool shared = false;

		for (int w = 0; w < NVME_WRITERS && !shared; w++)
			for (int j = 0; j < NVME_WRITES && !shared; j++) {
				struct io_interval write = timing->writes[w][j];

				shared = calls[i].start < write.end && write.start < calls[i].end;
			}
		overlap += shared;
	}
	return overlap;
}

static void concurrent_nvme_probe(int writable)
{
	const char *device;
	const char *workspace_option = getenv("compressfs_read_workspaces");
	const char *sustained_option = getenv("compressfs_sustained_mib");
	unsigned long sustained_mib = sustained_option ? strtoul(sustained_option, NULL, 10) : 0;
	bool wide_payload = getenv("compressfs_nvme_wide") != NULL;
	bool indexed = getenv("compressfs_concurrent_indexed") != NULL;
	bool dir_fsync = indexed && getenv("compressfs_clean_dir_fsync") != NULL;
	bool clean_fsync = dir_fsync || (indexed && getenv("compressfs_clean_fsync") != NULL);
	bool truncate = getenv("compressfs_mixed_truncate") != NULL;
	struct stat device_stat;
	const size_t samples = NVME_FILES * NVME_SAMPLES_PER_FILE;
	struct nvme_samples *timing = mmap(NULL, sizeof(*timing), PROT_READ | PROT_WRITE,
					   MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	uint64_t *latencies;

	check(timing != MAP_FAILED, "allocate shared I/O timing samples");
	latencies = timing->latencies;

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "NVMe probe devtmpfs");
	load("/compressfs.ko", "");
	device = probe_device();
	check(mount("sysfs", "/sys", "sysfs", 0, NULL) == 0, "mount sysfs for NVMe stats");
	if (wide_payload) {
		check(stat(device, &device_stat) == 0, "stat traced NVMe namespace");
		check(mkdir("/trace", 0700) == 0, "create tracefs mount point");
		check(mount("tracefs", "/trace", "tracefs", 0, NULL) == 0, "mount NVMe tracefs");
		trace_setting("/trace/tracing_on", "0");
		trace_setting("/trace/trace_clock", "global");
		trace_setting("/trace/buffer_size_kb", "1024");
		trace_setting("/trace/events/block/block_rq_issue/enable", "1");
		trace_setting("/trace/events/block/block_rq_complete/enable", "1");
		trace_setting("/trace/events/nvme/nvme_setup_cmd/enable", "1");
		compare_sequential_nvme_folios(device, device_stat.st_rdev);
	}

	if (indexed && sustained_mib) {
		sustained_nvme_writes(device, sustained_mib);
		goto unmount_sysfs;
	}
	for (int pass = 0; pass < (indexed ? 3 : writable ? 4 : 2); pass++) {
		int concurrent = pass != 0;
		int mixed = pass >= 2;
		int deferred = pass == 3;
		pid_t writers[NVME_WRITERS];
		const char *paths[] = { ROOT "/writer", ROOT "/writer2" };
		unsigned long long sequence;
		pid_t readers[NVME_FILES];
		int gate[2], root;
		uint64_t start, elapsed;
		unsigned long long contentions, wait, decode, crc, sectors, user_bytes;
		unsigned long long snapshot_contentions, snapshot_wait;
		unsigned long long buffer_hits, buffer_misses;
		unsigned long long workspaces, fallbacks;
		const char *options = indexed ? "verify_allocations" : deferred ? "writeback" : NULL;
		char option_buffer[64];

		int block = open_file(device);

		check(ioctl(block, BLKFLSBUF, 0) == 0, "drop detached NVMe device cache");
		close(block);
		if (workspace_option) {
			int length = snprintf(option_buffer, sizeof(option_buffer), "%s%sread_workspaces=%s",
					      options ? options : "", options ? "," : "", workspace_option);

			check(length > 0 && (size_t)length < sizeof(option_buffer), "format workspace mount option");
			options = option_buffer;
		}
		check(mount(device, ROOT, "compressfs", writable ? 0 : MS_RDONLY, options) == 0,
		      "mount NVMe image");
		root = open_file(ROOT);
		workspaces = io_metric(root, "read_workspaces");
		if (workspace_option)
			check(workspaces == strtoull(workspace_option, NULL, 10), "report requested workspace count");
		sequence = report_metric(root, STATS_XATTR, "sequence");
		unsigned long long directory_reads = indexed && mixed ?
			io_metric(root, "indexed_directory_page_reads") : 0;
		buffer_hits = io_metric(root, "read_buffer_hits");
		buffer_misses = io_metric(root, "read_buffer_misses");
		sectors = nvme_sectors_read();
		user_bytes = io_metric(root, "read_iter_bytes");
		if (wide_payload) {
			trace_setting("/trace/trace", "\n");
			trace_setting("/trace/tracing_on", "1");
		}
		start = monotonic_ns();
		if (concurrent) {
			check(pipe(gate) == 0, "create NVMe start gate");
			for (int i = 0; i < NVME_FILES; i++) {
				readers[i] = fork();
				check(readers[i] >= 0, "fork NVMe reader");
				if (!readers[i]) {
					char token;

					close(gate[1]);
					check(read(gate[0], &token, 1) == 0, "wait for NVMe start");
					close(gate[0]);
					size_t first = i * NVME_SAMPLES_PER_FILE;

					sample_nvme_file(i, NVME_SAMPLES_PER_FILE, latencies + first,
							 mixed ? timing->reads + first : NULL,
							 mixed && clean_fsync ? timing->syncs + first : NULL,
							 false);
					_exit(0);
				}
			}
			for (int w = 0; mixed && w < NVME_WRITERS; w++) {
				writers[w] = fork();
				check(writers[w] >= 0, "fork checkpoint writer");
				if (!writers[w]) {
					unsigned char payload[4096];
					char token;
					int fd = open(paths[w], O_WRONLY | (deferred ? 0 : O_SYNC));
					int clean = deferred ? open_file(ROOT "/file0") : -1;

					check(fd >= 0, "open mixed workload writer");
					close(gate[1]);
					check(read(gate[0], &token, 1) == 0, "wait for writer start");
					close(gate[0]);
					for (int i = 0; i < NVME_WRITES; i++) {
						memset(payload, i + NVME_WRITES * w, sizeof(payload));
						timing->writes[w][i].start = monotonic_ns();
						if (truncate)
							check(ftruncate(fd, i % 2 ? 4096 : CHUNK + 19) == 0,
							      "publish mixed workload truncate");
						else
							check(pwrite(fd, payload, sizeof(payload), 0) == sizeof(payload),
							      "publish mixed workload overwrite");
						if (deferred) {
							check(fsync(clean) == 0, "sync unrelated clean file during writeback");
							check(fsync(fd) == 0, "drain mixed workload writeback");
						}
						timing->writes[w][i].end = monotonic_ns();
					}
					close(fd);
					if (deferred)
						close(clean);
					_exit(0);
				}
			}
			close(gate[0]);
			start = monotonic_ns();
			close(gate[1]);
			for (int i = 0; i < NVME_FILES; i++) {
				int status;

				check(waitpid(readers[i], &status, 0) == readers[i] &&
				      WIFEXITED(status) && !WEXITSTATUS(status), "join NVMe reader");
			}
		} else {
			for (int i = 0; i < NVME_FILES; i++)
				sample_nvme_file(i, 0, latencies + i * NVME_SAMPLES_PER_FILE, NULL, NULL, false);
		}
		elapsed = monotonic_ns() - start;
		if (wide_payload)
			trace_setting("/trace/tracing_on", "0");
		sectors = nvme_sectors_read() - sectors;
		user_bytes = io_metric(root, "read_iter_bytes") - user_bytes;
		check(user_bytes == samples * 4096, "account all read bytes across guest CPUs");
		buffer_hits = io_metric(root, "read_buffer_hits") - buffer_hits;
		buffer_misses = io_metric(root, "read_buffer_misses") - buffer_misses;
		printf("VM: %llu backing buffer hits, %llu misses\n", buffer_hits, buffer_misses);
		if (!writable)
			check(buffer_hits && buffer_misses && buffer_misses * 8 >= sectors,
			      "sampled backing buffers account for cache reuse and device reads");
		if (wide_payload) {
			check(sectors * 512 >= samples * 65536,
			      "wide NVMe probe fetches at least 64 KiB per sampled chunk on average");
			verify_read_overlap(device_stat.st_rdev, sectors, concurrent);
		}
		qsort(latencies, samples, sizeof(*latencies), compare_latency);
		contentions = io_metric(root, "read_lock_contentions");
		wait = io_metric(root, "read_lock_wait_ns");
		snapshot_contentions = io_metric(root, "snapshot_read_contentions");
		snapshot_wait = io_metric(root, "snapshot_read_wait_ns");
		check(snapshot_contentions <= contentions && snapshot_wait <= wait,
		      "snapshot lock waits are included in read lock totals");
		check(writable || (!snapshot_contentions && !snapshot_wait),
		      "initially read-only mount bypasses snapshot lock");
		decode = io_metric(root, "decode_ns");
		crc = io_metric(root, "payload_crc_ns");
		check(io_metric(root, "decode_attempts") == samples &&
		      !io_metric(root, "decode_errors"), "one decode per sampled chunk");
		check(io_metric(root, "payload_crc_calls") >= samples && crc &&
		      !io_metric(root, "payload_crc_errors"), "sampled chunks pass payload CRC");
		fallbacks = io_metric(root, "read_workspace_fallbacks");
		check(concurrent || (!contentions && !wait && !fallbacks),
		      "serial reads have uncontended mount lock and no workspace fallbacks");
		check(workspaces > 1 || !fallbacks, "single-workspace mount cannot fall back");
		printf("VM: %llu demand reads used an alternate decode workspace\n", fallbacks);
		printf("VM: %s mount, %d NVMe reader(s)%s, %llu decode workspaces, %zu cold pages, %llu ns elapsed, "
		       "p50 %llu ns, p99 %llu ns, %llu device bytes read, "
		       "%llu lock contentions, %llu ns waiting, %llu ns decoding, %llu ns checking payload CRC, "
		       "%llu snapshot contentions, %llu ns snapshot wait\n",
		       writable ? "writable" : "read-only", concurrent ? NVME_FILES : 1,
		       deferred ? " with writeback and fsync" :
		       mixed && truncate ? " with synchronous truncates" :
		       mixed ? " with synchronous checkpoint writers" : "",
		       workspaces, samples,
		       (unsigned long long)elapsed,
		       (unsigned long long)latencies[(samples + 1) / 2 - 1],
		       (unsigned long long)latencies[(99 * samples + 99) / 100 - 1],
		       sectors * 512, contentions, wait, decode, crc, snapshot_contentions, snapshot_wait);
		if (!concurrent) {
			sample_resident_nvme_pages(root, latencies);
			verify_contended_nvme_readahead(root, 4);
			verify_contended_nvme_readahead(root, 16);
		}
		if (mixed) {
			int status;
			unsigned char expected[4096];
			int fd;

			for (int w = 0; w < NVME_WRITERS; w++)
				check(waitpid(writers[w], &status, 0) == writers[w] &&
				      WIFEXITED(status) && !WEXITSTATUS(status), "join checkpoint writer");
			printf("VM: %zu of %zu read calls overlapped a checkpoint writer call sequence\n",
			       nvme_writer_overlap(timing->reads, samples, timing), samples);
			if (clean_fsync) {
				for (size_t i = 0; i < samples; i++)
					latencies[i] = timing->syncs[i].end - timing->syncs[i].start;
				qsort(latencies, samples, sizeof(*latencies), compare_latency);
				printf("VM: clean indexed %s fsync p50 %llu ns, p99 %llu ns, %zu of %zu overlapped writers\n",
				       dir_fsync ? "directory" : "file",
				       (unsigned long long)latencies[(samples + 1) / 2 - 1],
				       (unsigned long long)latencies[(99 * samples + 99) / 100 - 1],
				       nvme_writer_overlap(timing->syncs, samples, timing), samples);
			}
			check(report_metric(root, STATS_XATTR, "sequence") == sequence + NVME_WRITERS * NVME_WRITES,
			      "mixed workload published 64 checkpoints");
			if (indexed)
				check(io_metric(root, "indexed_directory_page_reads") == directory_reads,
				      "mixed indexed data updates reuse the verified directory tree");
			unsigned long long starts = io_metric(root, "writeback_starts");
			unsigned long long queue_ns = io_metric(root, "writeback_queue_ns");
			unsigned long long drains = io_metric(root, "writeback_drains");
			unsigned long long drain_ns = io_metric(root, "writeback_drain_ns");
			unsigned long long fsync_skips = io_metric(root, "writeback_fsync_skips");
			unsigned long long fsync_wait = io_metric(root, "writeback_fsync_wait_ns");
			unsigned long long slot_waits = io_metric(root, "checkpoint_slot_waits");
			unsigned long long slot_wait = io_metric(root, "checkpoint_slot_wait_ns");
			unsigned long long preflush_ns = io_metric(root, "preflush_ns");
			unsigned long long final_flush_ns = io_metric(root, "final_flush_ns");

			check(starts == (deferred ? NVME_WRITERS * NVME_WRITES : 0U) && (queue_ns > 0) == deferred &&
			      !drains && !drain_ns,
			      "mixed writers wait for checkpoint outcomes without draining worker cleanup");
			check((fsync_wait > 0) == deferred, "regular file fsync waits for its own deferred checkpoint");
			check((slot_waits > 0) == (slot_wait > 0), "account for checkpoint slot waits");
			check((fsync_skips > 0) == deferred,
			      "clean file fsync skips unrelated deferred publication");
			check(preflush_ns && final_flush_ns &&
			      preflush_ns + final_flush_ns == io_metric(root, "flush_ns"),
			      "both checkpoint flush stages account for total flush time");
			printf("VM: %s checkpoints, %llu writeback starts, %llu ns in queue, "
			       "%llu drains, %llu ns draining, %llu ns preflush, %llu ns final flush\n",
			       deferred ? "deferred" : "synchronous", starts, queue_ns, drains,
			       drain_ns, preflush_ns, final_flush_ns);
			printf("VM: %s checkpoints, %llu slot waits, %llu ns waiting for slots, %llu ns waiting in file fsync\n",
			       deferred ? "deferred" : "synchronous", slot_waits, slot_wait, fsync_wait);
			close(root);
			check(umount(ROOT) == 0, "unmount mixed NVMe image");
			check(mount(device, ROOT, "compressfs", MS_RDONLY, NULL) == 0,
			      "reopen mixed NVMe image read-only");
			for (int w = 0; w < NVME_WRITERS; w++) {
				fd = open_file(paths[w]);
				if (truncate) {
					struct stat st;

					check(fstat(fd, &st) == 0 && st.st_size == sizeof(expected) && !st.st_blocks,
					      "final truncate remains sparse at the expected size after remount");
					memset(expected, 0, sizeof(expected));
				} else {
					memset(expected, NVME_WRITES * (w + 1) - 1, sizeof(expected));
				}
				check_window(fd, expected, sizeof(expected), 0, sizeof(expected));
				close(fd);
			}
		} else {
			close(root);
		}
		check(umount(ROOT) == 0, "unmount NVMe image");
	}
unmount_sysfs:
	check(umount("/sys") == 0, "unmount NVMe stats sysfs");
	if (wide_payload) {
		trace_setting("/trace/events/block/block_rq_issue/enable", "0");
		trace_setting("/trace/events/block/block_rq_complete/enable", "0");
		trace_setting("/trace/events/nvme/nvme_setup_cmd/enable", "0");
		check(umount("/trace") == 0, "unmount NVMe tracefs");
	}
	check(munmap(timing, sizeof(*timing)) == 0, "unmap I/O timing samples");
	puts("COMPRESSFS_CONCURRENT_NVME_PASS");
}

static void expect_offline_check(const char *device, const char *option,
				 const char *output, int expected)
{
	int status;
	pid_t child = fork();

	check(child >= 0, "fork offline checker");
	if (!child) {
		if (output)
			execl("/fsck.compressfs", "fsck.compressfs", option, output, device, NULL);
		else
			execl("/fsck.compressfs", "fsck.compressfs", option, device, NULL);
		_exit(127);
	}
	check(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
	      WEXITSTATUS(status) == expected, "offline checker status");
}

static void checkpoint_read_fault(void)
{
	int fd, root;
	const char *device;

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "checkpoint probe devtmpfs");
	load("/compressfs.ko", "");
	device = probe_device();
	check(mount(device, ROOT, "compressfs", 0, NULL) < 0 && errno == EIO,
	      "checkpoint read fault refuses writable fallback");
	check(mount(device, ROOT, "compressfs", MS_RDONLY, NULL) == 0,
	      "checkpoint read fault permits readonly fallback");
	root = open_file(ROOT);
	check(space_stats(root).sequence == 1 &&
	      report_metric(root, STATS_XATTR, "checkpoint_degraded") == 1 &&
	      !report_metric(root, STATS_XATTR, "allocatable_data_bytes") &&
	      io_metric(root, "read_errors") > 0, "report degraded checkpoint after read fault");
	fd = open_file(ROOT "/sample");
	check_window(fd, (const unsigned char *)"old", 3, 0, 3);
	close(fd);
	close(root);
	check(umount(ROOT) == 0, "unmount checkpoint read fault fixture");
	if (getenv("compressfs_fsck")) {
		expect_offline_check(device, "-n", NULL, 8);
		expect_offline_check(device, "--repair-copy", "/recovered.cfs", 1);
		expect_offline_check("/recovered.cfs", "-n", NULL, 0);
	}
	puts("COMPRESSFS_CHECKPOINT_READ_FAULT_PASS");
}

static void indexed_checkpoint_read_fault(bool newest_unreadable)
{
	static const unsigned char payload[] = "indexed recovery payload";

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "indexed fault devtmpfs");
	load("/compressfs.ko", "");
	const char *device = probe_device();

	check(mount(device, ROOT, "compressfs", 0, "verify_allocations") < 0 && errno == EIO,
	      "indexed header I/O failure refuses writable fallback");
	check(mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "indexed read-only mount uses the readable checkpoint header");
	int root = open_file(ROOT);
	int fd = open_file(ROOT "/sample");
	struct stat info;

	check(report_metric(root, STATS_XATTR, "checkpoint_degraded") == 1 &&
	      report_metric(root, STATS_XATTR, "checkpoint_roots") == 1 &&
	      report_metric(root, STATS_XATTR, "sequence") == !newest_unreadable &&
	      report_metric(root, STATS_XATTR, "checkpoint_fallback_error") == EIO &&
	      report_metric(root, STATS_XATTR, "checkpoint_error") == 0 &&
	      io_metric(root, "read_errors") > 0 &&
	      fstat(fd, &info) == 0 && (info.st_mode & 0777) == (newest_unreadable ? 0644 : 0600),
	      "indexed read-only mount reports the surviving checkpoint");
	record_volume_sample("/degraded.sqlite");
	export_stats("/degraded.sqlite", "/degraded.jsonl", false);
	char saved[4096];
	FILE *history = fopen("/degraded.jsonl", "r");

	check(history && fgets(saved, sizeof(saved), history) &&
	      strstr(saved, "\"checkpoint_fallback_error\":\"5\"") &&
	      strstr(saved, "\"checkpoint_error\":\"0\"") && fclose(history) == 0,
	      "persist mount fallback independently of write errors in SQLite");
	check(report_metric(fd, STATS_XATTR, "checkpoint_degraded") == 1 &&
	      report_metric(fd, STATS_XATTR, "checkpoint_roots") == 1,
	      "file accounting reports degraded checkpoint redundancy");
	check_window(fd, payload, sizeof(payload) - 1, 0, sizeof(payload) - 1);
	close(fd);
	close(root);
	check(umount(ROOT) == 0, "unmount indexed checkpoint fault fixture");
	expect_offline_check(device, "-n", NULL, 4);
	char inspection[2048];

	inspect_device("--indexed", device, NULL, inspection, sizeof(inspection));
	check(strstr(inspection, "checkpoint_degraded=1\n") &&
	      strstr(inspection, "checkpoint_roots=1\n") &&
	      strstr(inspection, newest_unreadable ? "sequence=0\n" : "sequence=1\n") &&
	      !strstr(inspection, "free_data_bytes="),
	      "offline indexed inspection reports a surviving slot without free-space estimates");
	expect_offline_check(device, "--repair-in-place", NULL, 8);
	expect_offline_check(device, "--repair-copy", "/fixtures/indexed-recovered.cfs", 1);
	expect_offline_check("/fixtures/indexed-recovered.cfs", "-n", NULL, 0);
	load("/loop.ko", "max_loop=1");
	int loop = attach("indexed-recovered.cfs", 0);

	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "mount the indexed repair copy after a checkpoint I/O error");
	root = open_file(ROOT);
	fd = open_file(ROOT "/sample");
	check(report_metric(root, STATS_XATTR, "checkpoint_roots") == 2 &&
	      !report_metric(root, STATS_XATTR, "checkpoint_degraded") &&
	      report_metric(root, STATS_XATTR, "sequence") == (newest_unreadable ? 1 : 2) &&
	      fstat(fd, &info) == 0 && (info.st_mode & 0777) == (newest_unreadable ? 0644 : 0600),
	      "offline indexed recovery restores checkpoint redundancy and surviving permissions");
	check(report_metric(fd, STATS_XATTR, "checkpoint_degraded") == 0 &&
	      report_metric(fd, STATS_XATTR, "checkpoint_roots") == 2,
	      "file accounting reports restored checkpoint redundancy");
	check_window(fd, payload, sizeof(payload) - 1, 0, sizeof(payload) - 1);
	close(fd);
	close(root);
	check(umount(ROOT) == 0, "unmount the indexed repair copy");
	detach(loop);
	puts("COMPRESSFS_INDEXED_CHECKPOINT_READ_FAULT_PASS");
}

enum indexed_fault_update {
	INDEXED_FAULT_OVERWRITE,
	INDEXED_FAULT_PUNCH,
	INDEXED_FAULT_TRUNCATE,
};

static void indexed_payload_replacement_fault(enum indexed_fault_update update)
{
	enum { PUNCH = FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE };
	static const unsigned char replacement[] = "indexed replacement data";
	static const unsigned char zeros[sizeof(replacement) - 1];

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "indexed overwrite fault devtmpfs");
	load("/compressfs.ko", "");
	const char *device = probe_device();

	expect_offline_check(device, "-n", NULL, 4);
	check(mount(device, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount indexed metadata writable with the payload fault");
	int fd = open(ROOT "/sample", O_RDWR);
	int root = open_file(ROOT);

	check(fd >= 0, "open the unreadable file for update");
	ssize_t partial = update == INDEXED_FAULT_OVERWRITE ? pwrite(fd, "X", 1, 0) :
		fallocate(fd, PUNCH, 0, 1);

	check(partial < 0 && errno == EIO &&
	      report_metric(root, STATS_XATTR, "sequence") == 1,
	      "partial update cannot preserve unreadable bytes");
	unsigned long long failures = io_metric(root, "read_errors");

	ssize_t complete, expected = 0;
	switch (update) {
	case INDEXED_FAULT_OVERWRITE:
		complete = pwrite(fd, replacement, sizeof(zeros), 0);
		expected = sizeof(zeros);
		break;
	case INDEXED_FAULT_PUNCH:
		complete = fallocate(fd, PUNCH, 0, sizeof(zeros));
		break;
	case INDEXED_FAULT_TRUNCATE:
		complete = ftruncate(fd, 0);
		break;
	default:
		abort();
	}

	check(complete == expected && fsync(fd) == 0 && io_metric(root, "read_errors") == failures &&
	      report_metric(root, STATS_XATTR, "sequence") == 2,
	      "replace the entire unreadable extent without another device error");
	if (update != INDEXED_FAULT_OVERWRITE) {
		struct stat info;

		check(fstat(fd, &info) == 0 && info.st_blocks == 0 &&
		      report_metric(fd, STATS_XATTR, "allocated_bytes") == 0,
		      "full indexed deallocation is visible in stat and accounting");
	}
	check(close(fd) == 0 && close(root) == 0 && umount(ROOT) == 0,
	      "unmount the overwritten indexed payload");
	expect_offline_check(device, "-n", NULL, 4);
	expect_offline_check(device, "--repair-in-place", NULL, 1);
	expect_offline_check(device, "-n", NULL, 0);
	if (update == INDEXED_FAULT_TRUNCATE) {
		struct stat info;

		check(mount(device, ROOT, "compressfs", 0, "verify_allocations") == 0,
		      "mount the repaired truncated file for extension");
		fd = open(ROOT "/sample", O_RDWR);
		check(fd >= 0 && fstat(fd, &info) == 0 && info.st_size == 0 &&
		      ftruncate(fd, sizeof(zeros)) == 0 && fsync(fd) == 0 &&
		      close(fd) == 0 && umount(ROOT) == 0,
		      "extend the repaired empty file without bringing back the old extent");
	}
	check(mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "mount the recovered indexed overwrite");
	fd = open_file(ROOT "/sample");
	check_window(fd, update == INDEXED_FAULT_OVERWRITE ? replacement : zeros, sizeof(zeros), 0, sizeof(zeros));
	if (update != INDEXED_FAULT_OVERWRITE)
		check(lseek(fd, 0, SEEK_DATA) < 0 && errno == ENXIO,
		      "the discarded extent remains a hole after remount");
	check(close(fd) == 0 && umount(ROOT) == 0, "verify the replacement survived remount");
	puts("COMPRESSFS_INDEXED_CHECKPOINT_READ_FAULT_PASS");
}

static void indexed_checkpoint_contents_read_fault(bool metadata_fault)
{
	static const unsigned char payload[] = "indexed recovery payload";

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "indexed payload fault devtmpfs");
	load("/compressfs.ko", "");
	const char *device = probe_device();

	if (metadata_fault) {
		check(mount(device, ROOT, "compressfs", 0, "verify_allocations") < 0 && errno == EIO,
		      "refuse writable fallback after a metadata read fault");
		check(mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
		      "mount the older indexed checkpoint read-only");
		int root = open_file(ROOT);
		int sample = open_file(ROOT "/sample");

		check(report_metric(root, STATS_XATTR, "sequence") == 0 &&
		      report_metric(root, STATS_XATTR, "checkpoint_roots") == 1 &&
		      report_metric(root, STATS_XATTR, "checkpoint_degraded") == 1 &&
		      report_metric(root, STATS_XATTR, "checkpoint_fallback_error") == EIO,
		      "read-only fallback exposes the surviving generation and device error");
		check_window(sample, payload, sizeof(payload) - 1, 0, sizeof(payload) - 1);
		check(close(sample) == 0 && close(root) == 0 && umount(ROOT) == 0,
		      "unmount the degraded indexed checkpoint before offline repair");
	} else {
		check(mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
		      "mount valid indexed metadata despite the latent payload fault");
		int root = open_file(ROOT);
		int sample = open_file(ROOT "/sample");
		char byte = 'X';

		for (int attempt = 0; attempt < 2; attempt++)
			check(pread(sample, &byte, 1, 0) < 0 && errno == EIO && byte == 'X',
			      "failed payload reads return EIO without exposing data");
		check(report_metric(root, STATS_XATTR, "sequence") == 1 &&
		      report_metric(root, STATS_XATTR, "checkpoint_roots") == 2 &&
		      !report_metric(root, STATS_XATTR, "checkpoint_fallback_error") &&
		      io_metric(root, "read_errors") > 0,
		      "report the payload error without changing the mounted generation");
		check(close(sample) == 0 && close(root) == 0 && umount(ROOT) == 0,
		      "unmount the indexed payload fault before offline repair");
	}

	expect_offline_check(device, "-n", NULL, 4);
	expect_offline_check(device, "--repair-copy", "/fixtures/indexed-recovered.cfs", 1);
	expect_offline_check("/fixtures/indexed-recovered.cfs", "-n", NULL, 0);
	load("/loop.ko", "max_loop=1");
	int loop = attach("indexed-recovered.cfs", 0);

	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "mount the indexed repair copy after an indexed I/O error");
	int fd = open_file(ROOT "/sample");

	check_window(fd, payload, sizeof(payload) - 1, 0, sizeof(payload) - 1);
	check(close(fd) == 0 && umount(ROOT) == 0, "unmount the repaired payload copy");
	detach(loop);

	expect_offline_check(device, "--repair-in-place", NULL, 1);
	expect_offline_check(device, "-n", NULL, 0);
	check(mount(device, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount the original indexed device writable after in-place repair");
	fd = open(ROOT "/sample", O_RDWR);
	struct stat info;

	check(fd >= 0 && fstat(fd, &info) == 0 && (info.st_mode & 0777) == 0644 &&
	      report_metric(fd, STATS_XATTR, "checkpoint_roots") == 2 &&
	      report_metric(fd, STATS_XATTR, "checkpoint_degraded") == 0,
	      "in-place repair restores redundancy and surviving file permissions");
	check_window(fd, payload, sizeof(payload) - 1, 0, sizeof(payload) - 1);
	check(pwrite(fd, "R", 1, 0) == 1 && fsync(fd) == 0 && close(fd) == 0 &&
	      umount(ROOT) == 0, "publish a new write after in-place repair");
	expect_offline_check(device, "-n", NULL, 0);
	check(mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "remount the original indexed device after the resumed write");
	fd = open_file(ROOT "/sample");
	check_window(fd, (const unsigned char *)"Rndexed recovery payload",
		     sizeof(payload) - 1, 0, sizeof(payload) - 1);
	check(close(fd) == 0 && umount(ROOT) == 0, "unmount the verified repaired device");
	puts("VM: indexed in-place fault repair restored writable operation");
	puts("COMPRESSFS_INDEXED_CHECKPOINT_READ_FAULT_PASS");
}

static void paged_checkpoint_read_fault(void)
{
	static const unsigned char payload[] = "paged recovery payload";
	const char *device;
	int loop, fd;

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "paged checkpoint probe devtmpfs");
	load("/compressfs.ko", "");
	load("/loop.ko", "max_loop=1");
	device = probe_device();
	check(mount(device, ROOT, "compressfs", MS_RDONLY, NULL) < 0 && errno == EIO,
	      "paged mount propagates an unreadable checkpoint slot or root");
	int status;
	pid_t child = fork();
	check(child >= 0, "fork paged read-only recovery");
	if (!child) {
		execl("/mkcompressfs", "mkcompressfs", "--paged", "read", device, "sample",
		      "0", "64", "--output", "/fixtures/surviving", (char *)NULL);
		_exit(127);
	}
	check(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0,
	      "export the surviving paged checkpoint");
	fd = open_file("/fixtures/surviving");
	check_window(fd, payload, sizeof(payload) - 1, 0, sizeof(payload) - 1);
	close(fd);
	child = fork();
	check(child >= 0, "fork previous paged recovery");
	if (!child) {
		execl("/mkcompressfs", "mkcompressfs", "--paged", "read", device, "sample",
		      "0", "64", "--previous", "--output", "/fixtures/unreadable", (char *)NULL);
		_exit(127);
	}
	bool newest_root = getenv("compressfs_paged_newest_root_unreadable") != NULL;
	check(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
	      WEXITSTATUS(status) == (newest_root ? 0 : 1), "select the explicit previous checkpoint");
	if (newest_root) {
		fd = open_file("/fixtures/unreadable");
		check_window(fd, payload, sizeof(payload) - 1, 0, sizeof(payload) - 1);
		close(fd);
	} else {
		check(access("/fixtures/unreadable", F_OK) < 0 && errno == ENOENT,
		      "leave no export from an unavailable previous checkpoint");
	}
	expect_offline_check(device, "-n", NULL, 8);
	expect_offline_check(device, "--repair-copy", "/fixtures/recovered.cfs", 1);
	expect_offline_check("/fixtures/recovered.cfs", "-n", NULL, 0);
	loop = attach("recovered.cfs", 0);
	check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0,
	      "mount recovered paged copy");
	fd = open_file(ROOT "/sample");
	check_window(fd, payload, sizeof(payload) - 1, 0, sizeof(payload) - 1);
	unsigned long long repaired_sequence = newest_root || getenv("compressfs_paged_newest_unreadable") ? 1 : 2;
	check(report_metric(fd, STATS_XATTR, "sequence") == repaired_sequence,
	      "recovered paged copy published a new checkpoint");
	close(fd);
	check(umount(ROOT) == 0, "unmount recovered paged copy");
	detach(loop);
	puts("COMPRESSFS_PAGED_CHECKPOINT_READ_FAULT_PASS");
}

struct trim_interval { uint64_t start, end; };

static void sample_trim_writes(int fd, struct trim_interval *writes, const char *label)
{
	unsigned char payload[4096];
	uint64_t elapsed[TRIM_RACE_SAMPLES];

	for (int i = 0; i < TRIM_RACE_SAMPLES; i++) {
		memset(payload, 'a' + i, sizeof(payload));
		writes[i].start = monotonic_ns();
		check(pwrite(fd, payload, sizeof(payload), 0) == sizeof(payload) && fsync(fd) == 0,
		      "publish a sampled write and fsync");
		writes[i].end = monotonic_ns();
		elapsed[i] = writes[i].end - writes[i].start;
	}
	qsort(elapsed, TRIM_RACE_SAMPLES, sizeof(*elapsed), compare_latency);
	printf("VM: %d write+fsync operations %s, p50 %llu ns, max %llu ns\n",
	       TRIM_RACE_SAMPLES, label,
	       (unsigned long long)elapsed[(TRIM_RACE_SAMPLES - 1) / 2],
	       (unsigned long long)elapsed[TRIM_RACE_SAMPLES - 1]);
}

static void verify_trim_with_writes(int root, int fd)
{
	struct trim_interval *trims = mmap(NULL, TRIM_RACE_SAMPLES * sizeof(*trims),
				     PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	struct trim_interval writes[TRIM_RACE_SAMPLES];
	int gate[2], status;
	bool overlap = false;
	pid_t child;

	check(trims != MAP_FAILED && pipe(gate) == 0, "allocate FITRIM race state");
	sample_trim_writes(fd, writes, "without concurrent FITRIM");
	child = fork();
	check(child >= 0, "fork FITRIM competitor");
	if (!child) {
		char token;

		close(gate[1]);
		check(read(gate[0], &token, 1) == 0, "start FITRIM competitor");
		close(gate[0]);
		for (int i = 0; i < TRIM_RACE_SAMPLES; i++) {
			struct fstrim_range trim = { .len = UINT64_MAX };

			trims[i].start = monotonic_ns();
			check(ioctl(root, FITRIM, &trim) == 0 && trim.len > 0, "trim during writes");
			trims[i].end = monotonic_ns();
		}
		_exit(0);
	}
	close(gate[0]);
	close(gate[1]);
	sample_trim_writes(fd, writes, "with concurrent FITRIM");
	check(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
	      WEXITSTATUS(status) == 0, "join FITRIM competitor");
	for (int i = 0; i < TRIM_RACE_SAMPLES; i++)
		for (int j = 0; j < TRIM_RACE_SAMPLES; j++)
			overlap |= writes[i].start < trims[j].end && trims[j].start < writes[i].end;
	check(overlap, "a trim call overlaps a write and fsync interval");
	check(munmap(trims, TRIM_RACE_SAMPLES * sizeof(*trims)) == 0, "release FITRIM race state");
}

static void paged_fitrim_probe(void)
{
	const char *device;
	int root, fd, raw;
	void *block = NULL;
	char bytes[5];
	struct fstrim_range live = { .start = 8192, .len = 16384 };
	struct fstrim_range tail = {
		.start = 24576, .len = UINT64_MAX, .minlen = 64 * 1024 * 1024,
	};

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "paged trim devtmpfs");
	load("/compressfs.ko", "");
	device = probe_device();
	raw = open(device, O_RDONLY | O_DIRECT);
	check(raw >= 0 && posix_memalign(&block, 4096, 4096) == 0 &&
	      pread(raw, block, 4096, 24576) == 4096 && !memcmp(block, "stale", 5),
	      "read stale bytes from a free paged allocation");
	close(raw);
	expect_device_maintenance_format(device, "trim-device", "--paged", "--force", 0);
	raw = open(device, O_RDONLY | O_DIRECT);
	check(raw >= 0 && pread(raw, block, 4096, 24576) == 4096 &&
	      !memcmp(block, "\0\0\0\0\0", 5), "offline paged trim discarded the free allocation");
	close(raw);
	check(mount(device, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount NVMe paged trim fixture");
	verify_capacity_report(72 * 1024 * 1024, 76 * 1024 * 1024);
	expect_device_maintenance_format(device, "trim-device", "--paged", "--force", 1);
	expect_device_maintenance_format(device, "reclaim", "--paged", NULL, 1);
	expect_device_maintenance_format(device, "grow", "--paged", NULL, 1);
	root = open_file(ROOT);
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0 && ioctl(root, FITRIM, &live) == 0 && !live.len,
	      "paged FITRIM skips metadata and payloads from both roots");
	check(ioctl(root, FITRIM, &tail) == 0 && tail.len == 72 * 1024 * 1024 - 24576 &&
	      io_metric(root, "discard_calls") > 1 && io_metric(root, "discard_bytes") == tail.len,
	      "paged FITRIM resumes a large free range across discard batches");
	check(pread(fd, bytes, sizeof(bytes), 0) == sizeof(bytes) && !memcmp(bytes, "other", 5),
	      "current paged payload survives online discard");
	raw = open(device, O_RDONLY | O_DIRECT);
	check(raw >= 0 &&
	      pread(raw, block, 4096, 12288) == 4096 && !memcmp(block, "first", 5),
	      "retained paged payload survives discard on the underlying device");
	free(block);
	close(raw);
	check(pwrite(fd, "third", 5, 0) == 5 && fsync(fd) == 0,
	      "write into reclaimed paged space after discard");
	verify_trim_with_writes(root, fd);
	unsigned char expected[4096];

	memset(expected, 'a' + TRIM_RACE_SAMPLES - 1, sizeof(expected));
	check_window(fd, expected, sizeof(expected), 0, sizeof(expected));
	uint64_t sequence = report_metric(root, STATS_XATTR, "sequence");
	check(report_metric(root, STATS_XATTR, "retained_only_bytes") > 0,
	      "older paged checkpoint pins payload blocks before offline reclaim");
	close(fd);
	close(root);
	check(umount(ROOT) == 0, "unmount paged trim fixture");
	expect_device_maintenance_format(device, "reclaim", "--paged", NULL, 0);
	expect_device_maintenance_format(device, "grow", "--paged", NULL, 0);
	check(mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "mount grown NVMe paged filesystem");
	verify_capacity_report(76 * 1024 * 1024, 76 * 1024 * 1024);
	struct statfs space;
	check(statfs(ROOT, &space) == 0 && space.f_blocks == 76 * 1024 * 1024 / 4096,
	      "paged filesystem adopted the full NVMe namespace capacity");
	root = open_file(ROOT);
	fd = open_file(ROOT "/sample");
	check(report_metric(root, STATS_XATTR, "sequence") == sequence + 2 &&
	      !report_metric(root, STATS_XATTR, "retained_only_bytes"),
	      "offline reclaim and grow published two checkpoints without retained-only payloads");
	check_window(fd, expected, sizeof(expected), 0, sizeof(expected));
	close(fd);
	close(root);
	check(umount(ROOT) == 0, "unmount grown NVMe paged filesystem");
	puts("COMPRESSFS_NVME_TRIM_PASS");
}

static void nvme_trim_probe(int mounted)
{
	const char *device;
	int root, fd;
	unsigned char expected[4096];

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "NVMe trim devtmpfs");
	load("/compressfs.ko", "");
	device = probe_device();
	check(mount(device, ROOT, "compressfs", MS_RDONLY, NULL) == 0, "mount NVMe trim fixture");
	expect_device_maintenance(device, "trim-device", 1);
	if (mounted) {
		struct fstrim_range trim = { .len = UINT64_MAX, .minlen = CHUNK };
		struct fstrim_range live = { .start = 794624 + CHUNK, .len = 2 * CHUNK };
		struct fstrim_range tail = {
			.start = 794624 + 3 * CHUNK,
			.len = UINT64_MAX,
			.minlen = 64 * 1024 * 1024,
		};

		root = open_file(ROOT);
		check(ioctl(root, FITRIM, &trim) < 0 && errno == EROFS,
		      "FITRIM refuses read-only mounts");
		close(root);
		check(umount(ROOT) == 0, "unmount read-only FITRIM fixture");
		check(mount(device, ROOT, "compressfs", 0, "writeback") == 0, "mount writable FITRIM fixture");
		root = open_file(ROOT);
		check(ioctl(root, FITRIM, &live) == 0 && !live.len,
		      "FITRIM skips ranges owned by retained checkpoints");
		check(ioctl(root, FITRIM, &trim) == 0 && trim.len == 72 * 1024 * 1024 - 794624 - 2 * CHUNK,
		      "FITRIM reports all eligible free bytes");
		check(io_metric(root, "discard_calls") == 3 &&
		      io_metric(root, "discard_bytes") == trim.len &&
		      io_metric(root, "discard_ns") > 0 && !io_metric(root, "discard_errors"),
		      "account for completed discard windows");
		check(ioctl(root, FITRIM, &tail) == 0 &&
		      tail.len == 72 * 1024 * 1024 - tail.start &&
		      io_metric(root, "discard_calls") == 5,
		      "minimum length applies to the full gap across batches");
		unsigned char payload[4096];
		fd = open(ROOT "/writer", O_RDWR | O_CREAT | O_EXCL, 0600);
		check(fd >= 0, "create FITRIM race file");
		memset(payload, 'Z', sizeof(payload));
		check(write(fd, payload, sizeof(payload)) == sizeof(payload) && fsync(fd) == 0,
		      "seed the FITRIM overwrite workload");
		verify_trim_with_writes(root, fd);
		close(fd);
		close(root);
		check(umount(ROOT) == 0, "unmount after mounted discard");
	} else {
		check(umount(ROOT) == 0, "unmount before NVMe discard");
		expect_device_maintenance(device, "trim-device", 0);
	}
	expect_offline_check(device, "-n", NULL, 0);
	check(mount(device, ROOT, "compressfs", MS_RDONLY, NULL) == 0, "mount after NVMe discard");
	root = open_file(ROOT);
	check(space_stats(root).sequence == (mounted ? 5 + 2 * TRIM_RACE_SAMPLES : 3) &&
	      report_metric(root, STATS_XATTR, "checkpoint_roots") == 2 &&
	      report_metric(root, STATS_XATTR, "retained_only_bytes") == (mounted ? 4096 : CHUNK),
	      "NVMe discard preserves both roots and the older payload allocation");
	close(root);
	fd = open_file(ROOT "/sample");
	memset(expected, 'C', sizeof(expected));
	check_window(fd, expected, sizeof(expected), 0, sizeof(expected));
	close(fd);
	if (mounted) {
		fd = open_file(ROOT "/writer");
		memset(expected, 'a' + TRIM_RACE_SAMPLES - 1, sizeof(expected));
		check_window(fd, expected, sizeof(expected), 0, sizeof(expected));
		close(fd);
	}
	check(umount(ROOT) == 0, "unmount NVMe trim fixture");
	puts("COMPRESSFS_NVME_TRIM_PASS");
}

static void expect_native_mkfs(const char *device, bool force, const char *uuid, int expected)
{
	int status;
	pid_t child = fork();

	check(child >= 0, "fork native mkfs helper");
	if (!child) {
		if (uuid)
			execl("/mkfs.compressfs", "mkfs.compressfs", "--force", "--uuid", uuid, device, NULL);
		else if (force)
			execl("/mkfs.compressfs", "mkfs.compressfs", "--force", device, NULL);
		else
			execl("/mkfs.compressfs", "mkfs.compressfs", device, NULL);
		perror("exec native mkfs helper");
		_exit(127);
	}
	check(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
	      WEXITSTATUS(status) == expected, "native mkfs helper exit status");
}

static void verify_namespace_directory_cookies(void)
{
	struct guest_dirent {
		uint64_t ino;
		int64_t next;
		uint16_t length;
		uint8_t type;
		char name[];
	};
	enum { FILES = 256 };
	bool seen[FILES] = {};
	unsigned char buffer[64] __attribute__((aligned(8)));
	unsigned char replay[sizeof(buffer)] __attribute__((aligned(8)));
	int dir = open_file(ROOT "/namespace/worker-0");
	off_t cookie = 0;
	unsigned int dots = 0, files = 0, calls = 0;

	for (;;) {
		ssize_t count = syscall(SYS_getdents64, dir, buffer, sizeof(buffer));

		check(count >= 0, "read the indexed directory with a small buffer");
		if (!count)
			break;
		/* Replay a mid-directory cookie returned by an earlier syscall. */
		if (++calls == 50) {
			check(lseek(dir, cookie, SEEK_SET) == cookie &&
			      syscall(SYS_getdents64, dir, replay, sizeof(replay)) == count,
			      "resume indexed directory enumeration at an earlier cookie");
		}
		for (size_t offset = 0; offset < (size_t)count;) {
			const struct guest_dirent *entry = (const void *)(buffer + offset);
			const size_t header = offsetof(struct guest_dirent, name);

			check((size_t)count - offset > header && entry->length > header &&
			      entry->length <= (size_t)count - offset &&
			      memchr(entry->name, 0, entry->length - header) && entry->next > cookie,
			      "read a complete indexed directory record and advancing cookie");
			if (calls == 50) {
				const struct guest_dirent *again = (const void *)(replay + offset);

				check(again->length == entry->length && again->next == entry->next &&
				      again->ino == entry->ino && again->type == entry->type &&
				      !memcmp(again->name, entry->name, strlen(entry->name) + 1),
				      "replaying an indexed directory cookie returns the same records");
			}
			if (!strcmp(entry->name, ".") || !strcmp(entry->name, "..")) {
				check(dots < 2 && !files && entry->type == DT_DIR &&
				      !strcmp(entry->name, dots ? ".." : "."), "verify directory dot records");
				dots++;
			} else {
				unsigned int file;
				int consumed = 0;
				struct stat info;

				check(sscanf(entry->name, "artifact-%u%n", &file, &consumed) == 1 &&
				      consumed && !entry->name[consumed] && file < FILES && !seen[file] &&
				      entry->type == DT_REG && fstatat(dir, entry->name, &info, 0) == 0 &&
				      info.st_ino == entry->ino && info.st_size == 0,
				      "enumerate each indexed artifact exactly once with the correct inode");
				seen[file] = true;
				files++;
			}
			cookie = entry->next;
			offset += entry->length;
		}
	}
	check(dots == 2 && files == FILES && calls > 50 && close(dir) == 0,
	      "verify full indexed directory enumeration and EOF");
	puts("VM: indexed directory cookies resume without missing or duplicating files");
}

static void run_partition_replay(const char *partition, bool contention)
{
	char directory[] = ROOT "/vfio-contention.XXXXXX";
	char path[sizeof(directory) + sizeof("/workload")] = ROOT "/vfio-replay";
	char *workers = contention ? getenv("compressfs_contention_workers") : NULL;

	if (!workers)
		workers = contention ? "4" : "1";
	char *workload[] = {"/partition-workload", "write", path,
			    workers, contention ? "8" : "32",
			    "4", contention ? "8" : "24", NULL};

	check(mount(partition, ROOT, "compressfs", 0, "verify_allocations,pair_readahead") == 0,
	      "mount the test partition writable");
	if (contention) {
		check(mkdtemp(directory) != NULL, "create a unique contention run directory");
		int length = snprintf(path, sizeof(path), "%s/workload", directory);

		check(length >= 0 && (size_t)length < sizeof(path), "format the contention workload path");
		printf("VM: contention run directory /%s\n", strrchr(directory, '/') + 1);
	} else {
		struct stat existing;

		check(lstat(path, &existing) < 0 && errno == ENOENT, "require a fresh partition workload path");
	}
	int root = open_file(ROOT);

	printf("VM: starting the partition write and sync workload with %s worker(s)\n", workers);
	run_partition_command(workload);
	if (contention) {
		unsigned long long snapshots = io_metric(root, "snapshot_read_contentions");
		unsigned long long snapshot_wait = io_metric(root, "snapshot_read_wait_ns");
		unsigned long long slots = io_metric(root, "checkpoint_slot_waits");
		unsigned long long slot_wait = io_metric(root, "checkpoint_slot_wait_ns");
		unsigned long long admission = io_metric(root, "checkpoint_admission_waits");
		unsigned long long admission_wait = io_metric(root, "checkpoint_admission_wait_ns");
		unsigned long long retries = io_metric(root, "checkpoint_publisher_retries");
		unsigned long long preflush = io_metric(root, "preflush_ns");
		unsigned long long final_flush = io_metric(root, "final_flush_ns");
		unsigned long long publisher_snapshot = io_metric(root, "checkpoint_publisher_snapshot_ns");
		unsigned long long publisher_slot = io_metric(root, "checkpoint_publisher_slot_ns");
		unsigned long long prepares = io_metric(root, "indexed_prepare_calls");
		unsigned long long prepare_ns = io_metric(root, "indexed_prepare_ns");
		unsigned long long payload_ns = io_metric(root, "indexed_prepare_payload_ns");
		unsigned long long validation_ns = io_metric(root, "indexed_prepare_validation_ns");
		unsigned long long prepare_read_ns = io_metric(root, "indexed_prepare_read_ns");
		unsigned long long prepare_write_ns = io_metric(root, "indexed_prepare_write_ns");

		printf("VM: %llu snapshot lock contentions (%llu ns), %llu checkpoint slot waits (%llu ns)\n",
		       snapshots, snapshot_wait, slots, slot_wait);
		printf("VM: %llu publisher admission waits (%llu ns), %llu publisher retries\n",
		       admission, admission_wait, retries);
		printf("VM: checkpoint phases %llu ns publisher snapshot acquisition, "
		       "%llu ns publisher slot wait, %llu ns indexed preparation (%llu attempts)\n",
		       publisher_snapshot, publisher_slot, prepare_ns, prepares);
		check(publisher_snapshot && publisher_slot <= slot_wait && prepares && prepare_ns,
		      "account for checkpoint preparation and publisher waits");
		printf("VM: indexed preparation breakdown %llu ns payload and reservation, "
		       "%llu ns validation, %llu ns buffered reads, %llu ns staged writes\n",
		       payload_ns, validation_ns, prepare_read_ns, prepare_write_ns);
		check(payload_ns && validation_ns && payload_ns + validation_ns <= prepare_ns &&
		      prepare_read_ns && prepare_write_ns && prepare_read_ns + prepare_write_ns <= prepare_ns,
		      "account for indexed preparation stages");
		printf("VM: checkpoint flush time %llu ns preflush, %llu ns final flush\n", preflush, final_flush);
		if (strcmp(workers, "1"))
			check(snapshots || slots || admission, "observe filesystem contention");
	}
	check(close(root) == 0 && umount(ROOT) == 0, "unmount after partition workload writes");
	expect_offline_check(partition, "-n", NULL, 0);
	check(mount(partition, ROOT, "compressfs", MS_RDONLY, "verify_allocations,pair_readahead") == 0,
	      "remount the test partition read-only after the workload");
	workload[1] = "verify";
	run_partition_command(workload);
	check(umount(ROOT) == 0, "unmount after partition workload verification");
	puts(contention ? "COMPRESSFS_PARTITION_CONTENTION_PASS" : "COMPRESSFS_VFIO_REPLAY_PASS");
}

static void emulated_partition_contention(void)
{
	const char *partition = "/dev/nvme0n1p1";
	char *format[] = {"/mkfs.compressfs", "--force", "--attribute-format", (char *)partition, NULL};

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "contention probe devtmpfs");
	probe_device();
	run_partition_command(format);
	load("/compressfs.ko", "");
	run_partition_replay(partition, true);
}

static void inspect_vfio_partition(void)
{
	const char *partition = "/dev/nvme0n1p2";
	bool contention = getenv("compressfs_partition_contention") != NULL;
	bool replay = contention || getenv("compressfs_vfio_replay") != NULL;
	int read_only = 1;
	uint64_t capacity = 0;

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "VFIO devtmpfs");
	const char *disk = probe_device();
	int fd = open_file(disk);
	check(!strcmp(disk, "/dev/nvme0n1") &&
	      (replay || ioctl(fd, BLKROSET, &read_only) == 0) && close(fd) == 0,
	      "prepare the passed-through namespace");
	if (replay) {
		fd = open_file("/dev/nvme0n1p1");
		check(ioctl(fd, BLKROSET, &read_only) == 0 && close(fd) == 0,
		      "make the sibling partition read-only before replay");
	}
	fd = open_file(partition);
	const char *expected = getenv("compressfs_vfio_partition_bytes");

	check(ioctl(fd, BLKGETSIZE64, &capacity) == 0, "read the VFIO partition capacity");
	printf("VM: VFIO partition %s has %llu bytes, expected %s\n", partition,
	       (unsigned long long)capacity, expected ? expected : "(missing)");
	errno = 0;
	check(expected && capacity == strtoull(expected, NULL, 10),
	      "confirm the exact test partition capacity");
	check((replay || ioctl(fd, BLKROSET, &read_only) == 0) && close(fd) == 0,
	      "prepare the test partition");
	expect_offline_check(partition, "-n", NULL, 0);
	load("/compressfs.ko", "");
	check(mount(partition, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "mount the physical CompressFS partition read-only");
	check(umount(ROOT) == 0, "unmount the physical CompressFS partition");
	puts("COMPRESSFS_VFIO_INSPECT_PASS");
	if (!replay)
		return;

	run_partition_replay(partition, contention);
}

static void verify_indexed_mkfs(void)
{
	static const unsigned char expected_uuid[] = {
		0x82, 0x9e, 0x2b, 0x2f, 0xcb, 0xcd, 0x49, 0xd7,
		0xa1, 0xdf, 0xbd, 0x49, 0x2d, 0xfb, 0x43, 0x20,
	};
	static const char attribute[] = "user.qualification";
	static const char expected_attribute[] = {'a', 0, 'b'};
	struct fsuuid2 uuid;
	struct stat info;
	struct statfs space;
	char target[8];
	int fd;

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "native mkfs devtmpfs");
	load("/compressfs.ko", "");
	const char *device = probe_device();
	bool qualification = access("/partition-workload", X_OK) == 0;

	if (qualification) {
		device = "/dev/nvme0n1p1";
		int partition = open_file(device);
		uint64_t capacity = 0;

		check(ioctl(partition, BLKGETSIZE64, &capacity) == 0 &&
		      capacity == 64 * 1024 * 1024 && close(partition) == 0,
		      "confirm the disposable qualification partition capacity");
	}
	char *preflight[] = {"/mkfs.compressfs", "--check", (char *)device, NULL};
	char *overwrite[] = {"/mkfs.compressfs", "--force", "--overwrite", (char *)device, NULL};
	char *overwrite_without_force[] = {"/mkfs.compressfs", "--overwrite", (char *)device, NULL};

	expect_partition_command(preflight, 0);
	expect_partition_command(overwrite_without_force, 1);
	int read_only = 1;

	fd = open_file(device);
	check(ioctl(fd, BLKROSET, &read_only) == 0, "mark the blank NVMe device read-only");
	expect_partition_command(preflight, 1);
	expect_native_mkfs(device, true, NULL, 1);
	read_only = 0;
	check(ioctl(fd, BLKROSET, &read_only) == 0 && close(fd) == 0,
	      "restore writes to the disposable NVMe device");
	expect_partition_command(preflight, 0);
	expect_native_mkfs(device, false, NULL, 1);
	expect_native_mkfs(device, true, "00000000000000000000000000000000", 1);
	expect_native_mkfs(device, true, "829e2b2f-cbcd-49d7-a1df-bd492dfb432-", 1);
	if (qualification) {
		char *format[] = {"/mkfs.compressfs", "--force", "--attribute-format",
				  "--uuid", "829e2b2f-cbcd-49d7-a1df-bd492dfb4320",
				  (char *)device, NULL};

		expect_partition_command(format, 0);
	} else {
		expect_native_mkfs(device, true, "829e2b2f-cbcd-49d7-a1df-bd492dfb4320", 0);
	}
	check(mount(device, ROOT, "compressfs", 0, "verify_allocations") == 0 &&
	      stat(ROOT, &info) == 0 && (info.st_mode & 0777) == 0755 &&
	      info.st_uid == 0 && info.st_gid == 0 &&
	      statfs(ROOT, &space) == 0 && space.f_blocks == (qualification ? 16384 : 256) && space.f_files == 1,
	      "mount the empty extended volume with a single root inode");
	fd = open_file(ROOT);
	check(ioctl(fd, FS_IOC_GETFSUUID, &uuid) == 0 && uuid.len == sizeof(expected_uuid) &&
	      !memcmp(uuid.uuid, expected_uuid, sizeof(expected_uuid)),
	      "native mkfs preserves the requested volume UUID");
	close(fd);
	expect_partition_command(preflight, 1);
	expect_native_mkfs(device, true, NULL, 1);
	expect_partition_command(overwrite, 1);
	fd = open(ROOT "/file", O_CREAT | O_EXCL | O_WRONLY, 0644);
	check(fd >= 0 && write(fd, "seed", 4) == 4 && fsync(fd) == 0 && close(fd) == 0 &&
	      symlink("file", ROOT "/link") == 0,
	      "create a file and symbolic link on the newly formatted volume");
	if (qualification)
		check(setxattr(ROOT "/file", attribute, expected_attribute,
			       sizeof(expected_attribute), XATTR_CREATE) == 0,
		      "set a binary attribute on the qualification partition");
	check(umount(ROOT) == 0, "unmount the newly initialized volume");
	expect_partition_command(preflight, 1);
	expect_native_mkfs(device, true, NULL, 1);
	int block = open_file(device);

	read_only = 1;
	check(ioctl(block, BLKROSET, &read_only) == 0, "protect the formatted NVMe namespace");
	expect_partition_command(overwrite, 1);
	expect_offline_check(device, "-n", NULL, 0);
	expect_offline_check(device, "--repair-in-place", NULL, 8);
	check(mount(device, ROOT, "compressfs", 0, NULL) < 0 &&
	      (errno == EACCES || errno == EROFS), "reject a writable mount of the read-only namespace");
	check(mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "mount the validated read-only namespace");
	fd = open_file(ROOT "/link");
	check(read(fd, target, sizeof(target)) == 4 && !memcmp(target, "seed", 4),
	      "check the existing volume remained intact");
	close(fd);
	if (qualification)
		check(getxattr(ROOT "/file", attribute, target, sizeof(target)) ==
			      (ssize_t)sizeof(expected_attribute) &&
		      !memcmp(target, expected_attribute, sizeof(expected_attribute)),
		      "verify the binary attribute after read-only remount");
	check(umount(ROOT) == 0, "unmount the checked mkfs volume");
	read_only = 0;
	check(ioctl(block, BLKROSET, &read_only) == 0 && close(block) == 0,
	      "restore writes after the read-only lifecycle checks");
	if (qualification) {
		char *args[] = {"/partition-workload", "write", ROOT "/qualification", NULL};
		char *artifacts[] = {"/partition-workload", "write", ROOT "/artifacts",
				     "4", "2", "2", "24", NULL};
		char *namespace[] = {"/partition-workload", "write", ROOT "/namespace",
				     "4", "0", "1", "256", NULL};
		bool wide_namespace = getenv("compressfs_qualification_namespace") != NULL;

		check(mount(device, ROOT, "compressfs", 0, "verify_allocations") == 0,
		      "mount the formatted partition for qualification");
		char *mounted_sample[] = {"/cfsstat", "--record", "/qualification.sqlite", ROOT, NULL};
		char *offline_sample[] = {"/cfsstat", "--record-offline-volume", "/qualification.sqlite",
					(char *)device, NULL};
		char *compare_space[] = {"/cfsstat", "--check-space", "/qualification.sqlite",
				       "2", "3", NULL};
		char *delta = NULL;
		size_t delta_capacity = 0;
		FILE *report;

		run_partition_command(mounted_sample);
		int root = open_file(ROOT);
		unsigned long long committed = io_metric(root, "indexed_write_committed_bytes");
		/* Four workers write 32 records five times, then 24 two-record
		 * artifacts three times. Every record spans CHUNK + 13 bytes.
		 */
		unsigned long long workload_bytes = (4ULL * 32 * 5 + 4ULL * 24 * 2 * 3) *
						    (CHUNK + 13);

		run_partition_command(args);
		run_partition_command(artifacts);
		check(io_metric(root, "indexed_write_committed_bytes") - committed == workload_bytes &&
		      close(root) == 0, "partition workloads accounted for every committed byte");
		if (wide_namespace)
			run_partition_command(namespace);
		bool lean = access("/opt/lean/bin/lean", X_OK) == 0;

		if (lean) {
			check(mkdir(ROOT "/work", 0755) == 0, "prepare the Lean partition workspace");
			verify_partition_lean();
		}
		root = open_file(ROOT);

		if (wide_namespace) {
			unsigned long long reads = io_metric(root, "indexed_directory_page_reads");
			int seed = open(ROOT "/file", O_RDWR);

			check(reads > 0 && seed >= 0 && pwrite(seed, "CFS!", 4, 0) == 4 &&
			      fsync(seed) == 0 && close(seed) == 0 &&
			      io_metric(root, "indexed_directory_page_reads") == reads,
			      "overwrite with a populated namespace without rereading directory pages");
		}
		check(report_metric(root, STATS_XATTR, "indexed_extended") == 1 &&
		      report_metric(root, STATS_XATTR, "raw_extents") > 0 &&
		      report_metric(root, STATS_XATTR, "zstd_extents") > 0 && close(root) == 0,
		      "qualification committed both raw and compressed extents");
		run_partition_command(mounted_sample);
		export_stats_range("/qualification.sqlite", "/qualification-write.json", "1", "2");
		report = fopen("/qualification-write.json", "r");
		check(report && getline(&delta, &delta_capacity, report) > 0 &&
		      strstr(delta, "\"backing_per_user_bps\":{") &&
		      strstr(delta, "\"indexed_write_committed_bytes\":\"") &&
		      !strstr(delta, "\"indexed_write_committed_bytes\":\"0\""),
		      "qualification write delta accounts for committed user bytes and backing I/O");
		fclose(report);
		check(umount(ROOT) == 0, "unmount after the qualification writes");
		expect_offline_check(device, "-n", NULL, 0);
		run_partition_command(offline_sample);
		run_partition_command(compare_space);
		compare_space[3] = "1";
		expect_partition_command(compare_space, 1);
		puts("VM: stored indexed allocation reports agree only for matching checkpoints");
		check(mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
		      "remount the qualification volume read-only");
		root = open_file(ROOT);
		check(report_metric(root, STATS_XATTR, "free_data_bytes") > 0 &&
		      !report_metric(root, STATS_XATTR, "allocatable_data_bytes") && close(root) == 0,
		      "read-only accounting preserves free space while reporting no allocatable space");
		run_partition_command(mounted_sample);
		compare_space[3] = "4";
		run_partition_command(compare_space);
		puts("VM: read-only accounting matches the offline sample of the same checkpoint");
		args[1] = "verify";
		artifacts[1] = "verify";
		root = open_file(ROOT);
		unsigned long long delivered = io_metric(root, "read_iter_bytes");
		unsigned long long expected_read = (4ULL * 32 + 4ULL * 24 * 2) * (CHUNK + 13);

		run_partition_command(args);
		run_partition_command(artifacts);
		check(io_metric(root, "read_iter_bytes") - delivered == expected_read &&
		      close(root) == 0, "partition verification accounted for every delivered byte");
		if (wide_namespace) {
			namespace[1] = "verify";
			run_partition_command(namespace);
			puts("VM: 1024 separately published empty files verified after remount");
			verify_namespace_directory_cookies();
			int seed = open_file(ROOT "/file");
			char data[4];

			check(read(seed, data, sizeof(data)) == sizeof(data) &&
			      !memcmp(data, "CFS!", sizeof(data)) && close(seed) == 0,
			      "verify the directory-reusing overwrite after remount");
			puts("VM: committed an overwrite without rereading the directory tree");
		}
		if (lean) {
			compare_partition_lean_outputs();
			consume_partition_lean();
			puts("VM: expanded Lean outputs match the guest RAM reference after remount");
		}
		run_partition_command(mounted_sample);
		export_stats_range("/qualification.sqlite", "/qualification-read.json", "4", "5");
		report = fopen("/qualification-read.json", "r");
		check(report && getline(&delta, &delta_capacity, report) > 0 &&
		      strstr(delta, "\"backing_per_user_bps\":{\"read\":\"") &&
		      strstr(delta, "\"write_bytes\":\"0\""),
		      "qualification read delta accounts for reads without backing writes");
		fclose(report);
		free(delta);
		check(umount(ROOT) == 0, "unmount the verified qualification volume");
		expect_offline_check(device, "-n", NULL, 0);
		puts("VM: separate SQLite deltas verified for writes and post-remount reads");
		puts("VM: partition qualification workload verified after remount");
	} else {
		char *with_attributes[] = {"/mkfs.compressfs", "--force", "--overwrite",
					   "--attribute-format", (char *)device, NULL};

		expect_partition_command(with_attributes, 0);
		expect_offline_check(device, "-n", NULL, 0);
		expect_partition_command(overwrite, 0);
		expect_offline_check(device, "-n", NULL, 0);
		check(mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0 &&
		      statfs(ROOT, &space) == 0 && space.f_files == 1 &&
		      access(ROOT "/file", F_OK) < 0 && errno == ENOENT &&
		      umount(ROOT) == 0, "overwrite replaces both checkpoints with an empty volume");
	}
	puts("COMPRESSFS_INDEXED_MKFS_PASS");
}

static void verify_indexed_salvage_volume(const char *device);

static void verify_indexed_decode_cache_fault(void)
{
	const char *directory = "/fixtures/salvage-output";
	const char *output = "/fixtures/salvage-output/image.cfs";
	char byte;
	int fd, root;
	const char *device;

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "decode cache devtmpfs");
	load("/compressfs.ko", "");
	device = probe_device();
	check(mount(device, ROOT, "compressfs", MS_RDONLY,
		    "verify_allocations,read_workspaces=1") == 0,
	      "mount indexed checksum-fault fixture with one decoder slot");
	fd = open_file(ROOT "/sample");
	root = open_file(ROOT);
	check(posix_fadvise(fd, 0, 0, POSIX_FADV_RANDOM) == 0 &&
	      pread(fd, &byte, 1, CHUNK) < 0 && errno == EIO &&
	      io_metric(root, "read_workspace_inits") == 1 &&
	      !io_metric(root, "decode_workspace_inits"),
	      "raw checksum failure does not allocate Zstd scratch");
	check(pread(fd, &byte, 1, 0) == 1 && byte == 'A' &&
	      io_metric(root, "decode_workspace_inits") == 1 &&
	      posix_fadvise(fd, 0, CHUNK, POSIX_FADV_DONTNEED) == 0,
	      "first compressed read initializes one decoder workspace");
	uint64_t decodes = io_metric(root, "decode_attempts");
	check(pread(fd, &byte, 1, CHUNK) < 0 && errno == EIO &&
	      pread(fd, &byte, 1, 0) == 1 && byte == 'A' &&
	      io_metric(root, "decode_attempts") == decodes + 1 &&
	      io_metric(root, "decode_workspace_inits") == 1,
	      "failed raw read invalidates generation-zero cached bytes and reuses the decoder");
	close(root);
	close(fd);
	check(mkdir(directory, 0700) == 0 &&
	      mount("tmpfs", directory, "tmpfs", 0, "size=16k") == 0,
	      "prepare a capacity-limited salvage destination");
	expect_offline_check(device, "--salvage-copy", output, 8);
	list(directory, 3);
	check(umount(ROOT) == 0, "unmount the checksum-fault fixture");
	expect_offline_check(device, "--salvage-copy", output, 8);
	list(directory, 3);
	check(mount(NULL, directory, "tmpfs", MS_REMOUNT, "size=2m") == 0,
	      "expand the salvage destination for a retry");
	expect_offline_check(device, "--salvage-copy", output, 1);
	expect_offline_check(output, "-n", NULL, 0);
	load("/loop.ko", "max_loop=1");
	int loop = attach("salvage-output/image.cfs", 1);

	verify_indexed_salvage_volume(LOOP);
	detach(loop);
	expect_offline_check(output, "-n", NULL, 0);
	check(umount(directory) == 0 && rmdir(directory) == 0,
	      "release the temporary salvage filesystem");
	puts("COMPRESSFS_INDEXED_DECODE_CACHE_PASS");
}

static void verify_indexed_salvage_volume(const char *device)
{
	struct stat info;
	unsigned char *expected = malloc(3 * CHUNK);
	int fd;

	check(expected != NULL, "allocate indexed salvage read oracle");
	memset(expected, 'A', CHUNK);
	memset(expected + CHUNK, 0, CHUNK);
	memset(expected + 2 * CHUNK, 'C', CHUNK);
	check(mount(device, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount the salvaged indexed volume writable");
	check(lstat(ROOT "/bad-link", &info) < 0 && errno == ENOENT &&
	      lstat(ROOT "/bad-link-alias", &info) < 0 && errno == ENOENT,
	      "salvage omits every name of the damaged symbolic link");
	fd = open(ROOT "/link", O_RDWR);
	check(fd >= 0 && fstat(fd, &info) == 0 && info.st_size == 3 * CHUNK &&
	      info.st_blocks == 16 && lseek(fd, 0, SEEK_HOLE) == CHUNK &&
	      lseek(fd, CHUNK, SEEK_DATA) == 2 * CHUNK,
	      "salvage keeps the symlink, file size, and exact recovered hole");
	for (size_t offset = 0; offset < 3 * CHUNK; offset += 4096)
		check_window(fd, expected, 3 * CHUNK, offset, 4096);
	check(pwrite(fd, "new!", 4, CHUNK + 100) == 4 && fsync(fd) == 0,
	      "write into the recovered hole and sync");
	memcpy(expected + CHUNK + 100, "new!", 4);
	close(fd);
	check(umount(ROOT) == 0 &&
	      mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "remount the updated salvage copy read-only");
	fd = open_file(ROOT "/link");
	check(fstat(fd, &info) == 0 && info.st_size == 3 * CHUNK && info.st_blocks == 24,
	      "recover the updated inode size and allocations");
	for (size_t offset = 0; offset < 3 * CHUNK; offset += 4096)
		check_window(fd, expected, 3 * CHUNK, offset, 4096);
	close(fd);
	check(umount(ROOT) == 0, "unmount the verified salvage copy");
	free(expected);
}

static void verify_indexed_attribute_fault(bool final, bool recovered, bool cut, bool acl)
{
	char value[4097];
	struct stat before, after;
	unsigned long long sequence;
	int fd, root;

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "attribute fault devtmpfs");
	load("/compressfs.ko", "");
	const char *device = probe_device();
	check(mount(device, ROOT, "compressfs", recovered ? MS_RDONLY : 0,
		    "verify_allocations") == 0, "mount attribute fault volume");
	root = open_file(ROOT);
	fd = open_file(ROOT "/sample");
	sequence = report_metric(root, STATS_XATTR, "sequence");
	check(fstat(fd, &before) == 0, "read attribute fault inode ctime");
	if (cut && !recovered) {
		memset(value, 'N', sizeof(value));
		check(sequence == 1 &&
		      (acl ? fchmod(fd, 0600) :
		       fsetxattr(fd, "user.fixture", value, sizeof(value), XATTR_REPLACE)) == 0 &&
		      fsync(fd) == 0 &&
		      report_metric(root, STATS_XATTR, "sequence") == 2,
		      "sync attribute replacement before abrupt shutdown");
		puts("COMPRESSFS_INDEXED_ATTRIBUTE_CUT");
		fflush(stdout);
		for (;;)
			pause();
	}
	if (recovered) {
		check(cut ? sequence == 2 : (sequence == 1 || (final && sequence == 2)),
		      "recover allowed xattr generation");
		check((before.st_ctim.tv_sec || before.st_ctim.tv_nsec) == (sequence == 2),
		      "recover ctime from the same generation as the attribute");
	} else {
		memset(value, 'N', sizeof(value));
		check(sequence == 1 &&
		      (acl ? fchmod(fd, 0600) :
		       fsetxattr(fd, "user.fixture", value, sizeof(value), XATTR_REPLACE)) == -1 &&
		      errno == EIO, "attribute replacement reports the injected flush error");
		check(fstat(fd, &after) == 0 &&
		      after.st_ctim.tv_sec == before.st_ctim.tv_sec &&
		      after.st_ctim.tv_nsec == before.st_ctim.tv_nsec &&
		      report_metric(root, STATS_XATTR, "sequence") == sequence &&
		      report_metric(root, STATS_XATTR, "frozen") == final &&
		      io_metric(root, "preflush_errors") == !final &&
		      io_metric(root, "final_flush_errors") == final,
		      "failed attribute publication preserves ctime and reports commit state");
	}
	if (acl) {
		check(fstat(fd, &after) == 0 &&
		      (after.st_mode & 0777) == (sequence == 2 ? 0600 : 0640) &&
		      fgetxattr(fd, "system.posix_acl_access", value, sizeof(value)) == 44 &&
		      value[30] == (sequence == 2 ? 0 : 4),
		      "ACL mask and inode mode belong to the same checkpoint");
	} else {
		check(fgetxattr(fd, "user.fixture", value, sizeof(value)) == sizeof(value),
		      "read complete attribute after flush failure");
		for (size_t i = 0; i < sizeof(value); i++)
			check(value[i] == (sequence == 2 ? 'N' : 'X'), "attribute bytes match checkpoint");
	}
	check(close(fd) == 0 && close(root) == 0 && umount(ROOT) == 0,
	      "unmount attribute fault volume");
	puts(recovered ? "COMPRESSFS_INDEXED_ATTRIBUTE_RECOVERY_PASS" :
	     "COMPRESSFS_INDEXED_ATTRIBUTE_FAULT_PASS");
}

static void exercise_attribute_tools(void)
{
	int fd = open(ROOT "/child/artifact", O_CREAT | O_EXCL | O_WRONLY, 0640);
	char *copy[] = {"/bin/cp", "-a", ROOT "/child", ROOT "/copied", NULL};
	char *archive[] = {"/bin/tar", "--acls", "--xattrs", "--xattrs-include=user.*",
			   "-C", ROOT, "-cf", "/metadata.tar", "child", NULL};
	char *extract[] = {"/bin/tar", "--acls", "--xattrs", "--xattrs-include=user.*",
			   "-C", ROOT "/extracted", "-xf", "/metadata.tar", NULL};

	check(fd >= 0 && write(fd, "payload", 7) == 7 &&
	      fsetxattr(fd, "user.binary", "a\0b", 3, 0) == 0 && close(fd) == 0 &&
	      link(ROOT "/child/artifact", ROOT "/child/alias") == 0,
	      "prepare data, xattr, ACL and hard-link fixtures");
	run_partition_command(copy);
	run_partition_command(archive);
	check(mkdir(ROOT "/extracted", 0700) == 0, "create archive extraction directory");
	run_partition_command(extract);

	char data[8192], attribute[4097];
	memset(data, 'R', sizeof(data));
	memset(attribute, 'A', sizeof(attribute));
	fd = open(ROOT "/offline-recompress", O_CREAT | O_EXCL | O_WRONLY, 0640);
	struct stat before;
	check(fd >= 0 && write(fd, data, sizeof(data)) == sizeof(data) && fsync(fd) == 0 &&
	      fstat(fd, &before) == 0 && before.st_blocks == sizeof(data) / 512 &&
	      fsetxattr(fd, "user.external", attribute, sizeof(attribute), XATTR_CREATE) == 0 &&
	      close(fd) == 0, "prepare raw file and external xattr for offline recompression");
}

static void verify_attribute_tools(void)
{
	const char *files[] = {ROOT "/child/artifact", ROOT "/copied/artifact",
			       ROOT "/extracted/child/artifact"};
	const char *aliases[] = {ROOT "/child/alias", ROOT "/copied/alias",
				 ROOT "/extracted/child/alias"};
	const char *directories[] = {ROOT "/child", ROOT "/copied", ROOT "/extracted/child"};
	char access[64], default_acl[64], value[64];
	ssize_t access_size = getxattr(files[0], "system.posix_acl_access", access, sizeof(access));
	ssize_t default_size = getxattr(directories[0], "system.posix_acl_default",
					default_acl, sizeof(default_acl));

	check(access_size == 44 && default_size == 44, "read source ACLs after remount");
	for (size_t i = 1; i < sizeof(files) / sizeof(files[0]); i++) {
		struct stat file, alias;
		int fd = open_file(files[i]);

		check(fstat(fd, &file) == 0 && stat(aliases[i], &alias) == 0 &&
		      (file.st_mode & 0777) == 0640 && file.st_nlink == 2 &&
		      file.st_ino == alias.st_ino &&
		      read(fd, value, sizeof(value)) == 7 && !memcmp(value, "payload", 7),
		      "copy and archive preserve file mode, hard links and data");
		check(fgetxattr(fd, "user.binary", value, sizeof(value)) == 3 &&
		      !memcmp(value, "a\0b", 3) &&
		      fgetxattr(fd, "system.posix_acl_access", value, sizeof(value)) == access_size &&
		      !memcmp(value, access, access_size) && close(fd) == 0 &&
		      getxattr(directories[i], "system.posix_acl_default", value, sizeof(value)) == default_size &&
		      !memcmp(value, default_acl, default_size),
		      "copy and archive preserve binary xattr and both ACL types");
	}
	puts("VM: cp and tar preserve indexed data and metadata after remount");
}

static void verify_attribute_enospc(const char *device)
{
	char small[8];
	char *external = malloc(3 * 4096);
	struct stat before, after;
	int root;
	unsigned long long sequence, windows;

	check(external != NULL, "allocate near-full attribute payload");
	memset(external, 'x', 3 * 4096);
	check(mount(device, ROOT, "compressfs", 0, NULL) == 0,
	      "mount freshly formatted attribute volume");
	root = open_file(ROOT);
	check(fsetxattr(root, "user.mkfs", "ok", 2, XATTR_CREATE) == 0 &&
	      fstat(root, &before) == 0 &&
	      report_metric(root, STATS_XATTR, "free_data_bytes") == 3 * 4096 &&
	      report_metric(root, STATS_XATTR, "largest_free_data_range_bytes") == 3 * 4096,
	      "leave exactly enough contiguous space for the replacement value");
	sequence = report_metric(root, STATS_XATTR, "sequence");
	windows = io_metric(root, "write_windows");
	check(fsetxattr(root, "user.mkfs", external, 3 * 4096, XATTR_REPLACE) == -1 &&
	      errno == ENOSPC, "reject xattr replacement with no metadata space");
	check(io_metric(root, "write_windows") > windows &&
	      report_metric(root, STATS_XATTR, "sequence") == sequence &&
	      !report_metric(root, STATS_XATTR, "frozen") &&
	      report_metric(root, STATS_XATTR, "free_data_bytes") == 3 * 4096 &&
	      fstat(root, &after) == 0 && before.st_ctim.tv_sec == after.st_ctim.tv_sec &&
	      before.st_ctim.tv_nsec == after.st_ctim.tv_nsec &&
	      fgetxattr(root, "user.mkfs", small, sizeof(small)) == 2 && !memcmp(small, "ok", 2),
	      "ENOSPC after staging preserves the live attribute, ctime and free space");
	check(close(root) == 0 && umount(ROOT) == 0 &&
	      mount(device, ROOT, "compressfs", 0, NULL) == 0 &&
	      getxattr(ROOT, "user.mkfs", small, sizeof(small)) == 2 && !memcmp(small, "ok", 2) &&
	      setxattr(ROOT, "user.mkfs", "retry", 5, XATTR_REPLACE) == 0 &&
	      getxattr(ROOT, "user.mkfs", small, sizeof(small)) == 5 && !memcmp(small, "retry", 5) &&
	      umount(ROOT) == 0, "remount and reuse previously staged space for a smaller attribute");
	free(external);
	puts("VM: near-full xattr replacement preserves the committed checkpoint");
}

static void verify_indexed_attributes(void)
{
	char contents[16];
	char value[4097], names[128];
	const char expected_names[] = "system.compressfs.stats\0user.fixture\0user.inline";
	const char *device;
	bool nvme = getenv("compressfs_nvme") != NULL;
	const char *bad_device = "/dev/vdb";
	const char *acl_device = "/dev/vdc";
	char nvme_devices[4][32];
	int fd, root;
	struct stat before, after;

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "attribute devtmpfs");
	load("/compressfs.ko", "");
	device = probe_device();
	if (nvme) {
		/* Resolve fixtures by volume UUID. Linux can register namespaces out of order. */
		unsigned int found = 0;
		for (int instance = 1; instance <= 4; instance++) {
			unsigned char checkpoint[4096];
			char path[32];
			int sector;
			snprintf(path, sizeof(path), "/dev/nvme0n%d", instance);
			int ns = open_file(path);
			check(ioctl(ns, BLKSSZGET, &sector) == 0 &&
			      sector == atoi(getenv("compressfs_nvme_sector")) &&
			      pread(ns, checkpoint, sizeof(checkpoint), 0) == sizeof(checkpoint) &&
			      close(ns) == 0,
			      "verify NVMe attribute fixture sector size and format");
			int id = checkpoint[0] ? checkpoint[23] - 0x20 : 3;
			check(id >= 0 && id < 4 && !(found & (1U << id)) &&
			      (id == 3 ? !checkpoint[0] : !memcmp(checkpoint, "CFSPG003", 8)),
			      "identify unique NVMe attribute fixture");
			found |= 1U << id;
			snprintf(nvme_devices[id], sizeof(nvme_devices[id]), "%s", path);
		}
		device = nvme_devices[0];
		acl_device = nvme_devices[1];
		bad_device = nvme_devices[2];
		char *format[] = {"/mkfs.compressfs", "--force", "--attribute-format", "--uuid",
				  "829e2b2fcbcd49d7a1dfbd492dfb4323", nvme_devices[3], NULL};
		run_partition_command(format);
		verify_attribute_enospc(nvme_devices[3]);
	}
	check(mount(device, ROOT, "compressfs", MS_RDONLY, NULL) == 0,
	      "mount attribute volume read-only with implicit allocation verification");
	root = open_file(ROOT);
	check(report_metric(root, STATS_XATTR, "free_data_bytes") > 0 && close(root) == 0,
	      "implicitly verified read-only mount reports allocation totals");
	fd = open_file(ROOT "/sample");
	check(read(fd, contents, sizeof(contents)) == sizeof(contents) &&
	      !memcmp(contents, "attribute volume", sizeof(contents)),
	      "read a regular file from the attribute volume");
	check(fgetxattr(fd, "user.fixture", NULL, 0) == sizeof(value) &&
	      fgetxattr(fd, "user.fixture", value, sizeof(value)) == sizeof(value),
	      "query and read an external attribute");
	for (size_t i = 0; i < sizeof(value); i++)
		check(value[i] == 'X', "external attribute bytes");
	check(fgetxattr(fd, "user.inline", value, sizeof(value)) == 3 &&
	      !memcmp(value, "a\0b", 3), "read binary inline attribute");
	check(fgetxattr(fd, "user.inline", value, 2) == -1 && errno == ERANGE &&
	      fgetxattr(fd, "user.absent", value, sizeof(value)) == -1 && errno == ENODATA,
	      "report short xattr buffer and missing name");
	check(flistxattr(fd, NULL, 0) == sizeof(expected_names) &&
	      flistxattr(fd, names, sizeof(names)) == sizeof(expected_names) &&
	      !memcmp(names, expected_names, sizeof(expected_names)) &&
	      flistxattr(fd, names, sizeof(expected_names) - 1) == -1 && errno == ERANGE,
	      "list accounting and persistent attribute names");
	check(close(fd) == 0 && umount(ROOT) == 0, "unmount attribute volume");
	check(mount(bad_device, ROOT, "compressfs", MS_RDONLY, NULL) == -1 &&
	      errno == EUCLEAN, "reject damaged attribute values in both checkpoints");
	if (!nvme)
		check(mount("/dev/vdd", ROOT, "compressfs", MS_RDONLY, NULL) == -1 &&
		      errno == EOPNOTSUPP &&
		      mount("/dev/vdd", ROOT, "compressfs", 0, NULL) == -1 && errno == EOPNOTSUPP,
		      "reject a volume with a security label the filesystem cannot enforce");
	check(mount(acl_device, ROOT, "compressfs", MS_RDONLY, NULL) == 0,
	      "mount persistent POSIX ACLs read-only");
	fd = open_file(ROOT "/sample");
	check(fgetxattr(fd, "system.posix_acl_access", value, sizeof(value)) == 44,
	      "read access ACL through Linux VFS");
	check(close(fd) == 0, "close ACL sample");
	root = open_file(ROOT);
	check(fgetxattr(root, "system.posix_acl_default", value, sizeof(value)) == 44 &&
	      close(root) == 0, "read imported default directory ACL through Linux VFS");
	/* The formatter fixture uses a named group that is mapped on the host. */
	uint32_t named_group = (unsigned char)value[24] |
		(uint32_t)(unsigned char)value[25] << 8 |
		(uint32_t)(unsigned char)value[26] << 16 |
		(uint32_t)(unsigned char)value[27] << 24;
	struct stat acl_owner;
	check(stat(ROOT "/sample", &acl_owner) == 0, "read imported ACL inode ownership");
	for (int allowed = 0; allowed <= 1; allowed++) {
		pid_t reader = fork();
		int result;
		check(reader >= 0, "fork ACL reader");
		if (!reader) {
			if (setgroups(0, NULL) || setgid(named_group + !allowed) ||
			    setuid(acl_owner.st_uid == 1234 ? 1235 : 1234))
				_exit(1);
			int file = open(ROOT "/sample", O_RDONLY);
			_exit(allowed ? file < 0 : file >= 0 || errno != EACCES);
		}
		check(waitpid(reader, &result, 0) == reader && WIFEXITED(result) &&
		      !WEXITSTATUS(result), "enforce named-group ACL during path permission check");
	}
	check(umount(ROOT) == 0, "unmount POSIX ACL volume");
	bool attribute_tools = getenv("compressfs_attribute_tools") != NULL;
	check(mount(acl_device, ROOT, "compressfs", 0,
		    attribute_tools ? "recompress=600" : NULL) == 0,
	      "mount writable volume with imported ACLs");
	mode_t old_umask = umask(077);
	fd = open(ROOT "/inherited", O_CREAT | O_EXCL | O_RDWR, 0666);
	struct stat inherited;
	check(fd >= 0 && fstat(fd, &inherited) == 0 &&
	      (inherited.st_mode & 0777) == 0640 &&
	      fgetxattr(fd, "system.posix_acl_access", value, sizeof(value)) == 44 &&
	      close(fd) == 0, "new file inherits access ACL and matching mode");
	fd = open_file(ROOT "/inherited");
	check(fchmod(fd, 0600) == 0 && fstat(fd, &inherited) == 0 &&
	      (inherited.st_mode & 0777) == 0600 &&
	      fgetxattr(fd, "system.posix_acl_access", value, sizeof(value)) == 44 &&
	      value[30] == 0 && close(fd) == 0,
	      "chmod publishes the access ACL mask and mode together");
	root = open_file(ROOT);
	unsigned long long acl_windows = io_metric(root, "write_windows");
	check(mkdir(ROOT "/child", 0777) == 0 &&
	      io_metric(root, "write_windows") - acl_windows == 2 &&
	      getxattr(ROOT "/child", "system.posix_acl_access", value, sizeof(value)) == 44 &&
	      getxattr(ROOT "/child", "system.posix_acl_default", value, sizeof(value)) == 44,
	      "batch inherited ACL, inode, and directory metadata before checkpoint");
	check(mkdir(ROOT "/retired-acl", 0777) == 0, "create directory with inherited ACLs");
	acl_windows = io_metric(root, "write_windows");
	check(rmdir(ROOT "/retired-acl") == 0 &&
	      io_metric(root, "write_windows") - acl_windows == 2 && close(root) == 0,
	      "batch directory removal and ACL retirement before checkpoint");
	umask(old_umask);
	check(removexattr(ROOT "/child", "system.posix_acl_default") == 0 &&
	      getxattr(ROOT "/child", "system.posix_acl_default", NULL, 0) == -1 && errno == ENODATA &&
	      setxattr(ROOT "/child", "system.posix_acl_default", value, 44, 0) == 0,
	      "remove and restore directory default ACL");
	fd = open_file(ROOT "/sample");
	check(fgetxattr(fd, "system.posix_acl_access", value, sizeof(value)) == 44,
	      "read ACL before direct replacement");
	value[30] = 0; /* Mask permissions in the fourth POSIX ACL entry. */
	check(fsetxattr(fd, "system.posix_acl_access", value, 44, 0) == 0 &&
	      fstat(fd, &inherited) == 0 && (inherited.st_mode & 0777) == 0600 &&
	      close(fd) == 0, "publish access ACL mask and inode permissions together");
	if (attribute_tools)
		exercise_attribute_tools();
	check(umount(ROOT) == 0 &&
	      mount(acl_device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0 &&
	      stat(ROOT "/sample", &inherited) == 0 && (inherited.st_mode & 0777) == 0600 &&
	      getxattr(ROOT "/sample", "system.posix_acl_access", value, sizeof(value)) == 44 &&
	      value[30] == 0 &&
	      getxattr(ROOT "/inherited", "system.posix_acl_access", value, sizeof(value)) == 44 &&
	      value[30] == 0 &&
	      stat(ROOT "/inherited", &inherited) == 0 && (inherited.st_mode & 0777) == 0600 &&
	      getxattr(ROOT "/child", "system.posix_acl_default", value, sizeof(value)) == 44,
	      "inherited ACLs survive remount");
	if (attribute_tools)
		verify_attribute_tools();
	check(umount(ROOT) == 0, "unmount verified ACL volume");
	check(mount(device, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount writable attribute volume");
	fd = open(ROOT "/sample", O_RDWR);
	root = open_file(ROOT);
	unsigned long long directory_reads = io_metric(root, "indexed_directory_page_reads");
	unsigned long long attribute_pages = io_metric(root, "indexed_attribute_validation_pages");
	unsigned long long attribute_reuses = io_metric(root, "indexed_attribute_claim_reuses");
	check(fd >= 0, "open indexed attribute file for mapped-read coherence test");
	char *mapping = mmap(NULL, sizeof(contents), PROT_READ, MAP_SHARED, fd, 0);
	check(mapping != MAP_FAILED && mapping[0] == 'a' &&
	      mprotect(mapping, sizeof(contents), PROT_READ | PROT_WRITE) == -1 && errno == EACCES,
	      "read shared mapping and reject a writable protection upgrade");
	check(pwrite(fd, "A", 1, 0) == 1 && fsync(fd) == 0 && *(volatile char *)mapping == 'A' &&
	      munmap(mapping, sizeof(contents)) == 0 &&
	      io_metric(root, "indexed_directory_page_reads") == directory_reads &&
	      io_metric(root, "indexed_attribute_validation_pages") == attribute_pages &&
	      io_metric(root, "indexed_attribute_claim_reuses") == attribute_reuses + 1 &&
	      fgetxattr(fd, "user.fixture", value, sizeof(value)) == sizeof(value),
	      "indexed write refreshes mapped reads and reuses verified attribute claims");
	check(fstat(fd, &before) == 0, "read ctime before xattr update");
	usleep(2000);
	unsigned long long xattr_windows = io_metric(root, "write_windows");
	check(fsetxattr(fd, "user.empty", "", 0, XATTR_CREATE) == 0 &&
	      io_metric(root, "write_windows") - xattr_windows == 2 &&
	      io_metric(root, "indexed_attribute_validation_pages") > attribute_pages &&
	      fstat(fd, &after) == 0 &&
	      (after.st_ctim.tv_sec != before.st_ctim.tv_sec ||
	       after.st_ctim.tv_nsec != before.st_ctim.tv_nsec) &&
	      fgetxattr(fd, "user.empty", value, sizeof(value)) == 0,
	      "batch inline attribute and inode metadata before slot publication");
	check(fsetxattr(fd, "user.empty", "bad", 3, XATTR_CREATE) == -1 && errno == EEXIST &&
	      fsetxattr(fd, "user.absent", "bad", 3, XATTR_REPLACE) == -1 && errno == ENODATA,
	      "honor xattr create and replace flags");
	memset(value, 'Y', sizeof(value));
	check(fsetxattr(fd, "user.fixture", value, sizeof(value), XATTR_REPLACE) == 0 &&
	      fremovexattr(fd, "user.empty") == 0 &&
	      fremovexattr(fd, "user.empty") == -1 && errno == ENODATA,
	      "replace an external value and remove an empty attribute");
	check(fsetxattr(fd, "trusted.fixture", "private", 7, XATTR_CREATE) == 0,
	      "create a trusted attribute");
	/* Replace the external value last so the older slot alone owns its old blocks. */
	memset(value, 'Z', sizeof(value));
	check(fsetxattr(fd, "user.fixture", value, sizeof(value), XATTR_REPLACE) == 0 &&
	      fsync(fd) == 0 &&
	      report_metric(root, STATS_XATTR, "retained_metadata_bytes") >= 2 * 4096,
	      "retain both old external attribute blocks in the older checkpoint");
	char *live_sample[] = {"/cfsstat", "--record", "/attribute.sqlite", ROOT, NULL};
	char *offline_sample[] = {"/cfsstat", "--record-offline-volume", "/attribute.sqlite",
				  (char *)device, NULL};
	char *compare_space[] = {"/cfsstat", "--check-space", "/attribute.sqlite", "1", "2", NULL};

	run_partition_command(live_sample);
	check(close(fd) == 0 && close(root) == 0 && umount(ROOT) == 0,
	      "unmount for offline xattr space accounting");
	run_partition_command(offline_sample);
	run_partition_command(compare_space);
	puts("VM: SQLite mounted and offline xattr space samples agree");
	check(mount(device, ROOT, "compressfs", 0, NULL) == 0,
	      "remount after xattr mutation");
	fd = open_file(ROOT "/sample");
	root = open_file(ROOT);
	check(fgetxattr(fd, "user.fixture", value, sizeof(value)) == sizeof(value) &&
	      fgetxattr(fd, "user.empty", NULL, 0) == -1 && errno == ENODATA &&
	      fstat(fd, &before) == 0 &&
	      (before.st_ctim.tv_sec > after.st_ctim.tv_sec ||
	       (before.st_ctim.tv_sec == after.st_ctim.tv_sec &&
	        before.st_ctim.tv_nsec >= after.st_ctim.tv_nsec)),
	      "reopen the replacement attribute, removal, and updated ctime");
	for (size_t i = 0; i < sizeof(value); i++)
		check(value[i] == 'Z', "persist replacement bytes");
	check(fgetxattr(fd, "trusted.fixture", value, sizeof(value)) == 7 &&
	      !memcmp(value, "private", 7), "read trusted attribute after remount");
	const char trusted_name[] = "trusted.fixture";
	ssize_t listed = flistxattr(fd, names, sizeof(names));
	check(listed > 0 && memmem(names, listed, trusted_name, sizeof(trusted_name)),
	      "privileged listing includes trusted attribute");
	pid_t child = fork();
	check(child >= 0, "fork unprivileged xattr reader");
	if (!child) {
		if (setgroups(0, NULL) || setgid(2345) || setuid(1234))
			_exit(1);
		listed = flistxattr(fd, names, sizeof(names));
		_exit(listed != sizeof(expected_names) ||
		      memcmp(names, expected_names, sizeof(expected_names)) ||
		      fgetxattr(fd, trusted_name, value, sizeof(value)) != -1 ||
		      errno != ENODATA ||
		      fsetxattr(fd, trusted_name, "change", 6, XATTR_REPLACE) != -1 ||
		      errno != EPERM);
	}
	int status;
	check(waitpid(child, &status, 0) == child && WIFEXITED(status) && !WEXITSTATUS(status),
	      "unprivileged process cannot list, read, or change trusted attributes");
	for (int i = 31; i >= 0; i--) {
		char name[32];
		snprintf(name, sizeof(name), "user.ordered-%02d", i);
		check(fsetxattr(fd, name, &i, sizeof(i), XATTR_CREATE) == 0,
		      "insert attribute before existing sorted keys");
	}
	for (int i = 0; i < 32; i++) {
		char name[32];
		int stored;
		snprintf(name, sizeof(name), "user.ordered-%02d", i);
		check(fgetxattr(fd, name, &stored, sizeof(stored)) == sizeof(stored) &&
		      stored == i && fremovexattr(fd, name) == 0,
		      "find and remove attributes after ordered inserts");
	}
	attribute_pages = io_metric(root, "indexed_attribute_validation_pages");
	attribute_reuses = io_metric(root, "indexed_attribute_claim_reuses");
	check(link(ROOT "/sample", ROOT "/alias") == 0 &&
	      rename(ROOT "/sample", ROOT "/moved") == 0 &&
	      unlink(ROOT "/alias") == 0 && unlink(ROOT "/moved") == 0 &&
	      fgetxattr(fd, "user.inline", value, sizeof(value)) == 3 &&
	      report_metric(root, STATS_XATTR, "orphan_inodes") == 1 &&
	      io_metric(root, "indexed_attribute_validation_pages") == attribute_pages &&
	      io_metric(root, "indexed_attribute_claim_reuses") == attribute_reuses + 4,
	      "attributes follow the inode across links, rename and open unlink");
	check(close(fd) == 0, "close unlinked attribute inode");
	for (int attempt = 0; attempt < 100 &&
	     report_metric(root, STATS_XATTR, "orphan_inodes"); attempt++)
		usleep(20000);
	check(!report_metric(root, STATS_XATTR, "orphan_inodes") &&
	      close(root) == 0 && umount(ROOT) == 0,
	      "reap attribute inode and unmount");
	puts("COMPRESSFS_INDEXED_ATTRIBUTES_PASS");
}

static void verify_indexed_salvage(void)
{
	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "indexed salvage devtmpfs");
	load("/compressfs.ko", "");
	verify_indexed_salvage_volume(probe_device());
	puts("COMPRESSFS_INDEXED_SALVAGE_PASS");
}

static void verify_indexed_cold_batch_space(const char *device)
{
	unsigned char *expected = malloc(2 * CHUNK);
	struct statfs space;
	int fd, root;

	check(expected != NULL, "allocate indexed cold batch data");
	memset(expected, 'R', CHUNK);
	memset(expected + CHUNK, 'Z', CHUNK);
	check(mount(device, ROOT, "compressfs", 0, "verify_allocations,recompress=600") == 0,
	      "mount indexed cold batch near the raw allocation reserve");
	fd = open(ROOT "/sample", O_RDWR);
	root = open_file(ROOT);
	check(fd >= 0 && fstatfs(fd, &space) == 0 && space.f_bavail == 99,
	      "allow one raw chunk and one compressed chunk without using the reserve");
	check(write(fd, expected, 2 * CHUNK) == 2 * CHUNK && fsync(fd) == 0 &&
	      report_metric(root, STATS_XATTR, "sequence") == 1,
	      "publish both indexed chunks in one checkpoint");
	check(report_metric(fd, STATS_XATTR, "raw_extents") == 1 &&
	      report_metric(fd, STATS_XATTR, "zstd_extents") == 1 &&
	      io_metric(root, "indexed_raw_deferrals") == 1 &&
	      io_metric(root, "indexed_raw_deferred_bytes") == CHUNK,
	      "account for raw deferral and inline compression within the batch");
	close(root);
	close(fd);
	check(umount(ROOT) == 0 &&
	      mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "remount the indexed cold batch");
	fd = open_file(ROOT "/sample");
	for (size_t offset = 0; offset < 2 * CHUNK; offset += 4096)
		check_window(fd, expected, 2 * CHUNK, offset, 4096);
	close(fd);
	check(umount(ROOT) == 0 &&
	      mount(device, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "remount the cold batch with inline compression");
	fd = open(ROOT "/sample", O_RDWR);
	root = open_file(ROOT);
	check(fd >= 0 && report_metric(root, STATS_XATTR, "recompress_candidates") == 1,
	      "reopen the raw candidate from the persisted batch");
	check(pwrite(fd, expected, 2 * CHUNK, 0) == 2 * CHUNK && fsync(fd) == 0 &&
	      report_metric(root, STATS_XATTR, "sequence") == 2 &&
	      report_metric(root, STATS_XATTR, "recompress_candidates") == 0 &&
	      report_metric(fd, STATS_XATTR, "zstd_extents") == 2,
	      "remove the replaced raw candidate while preserving both compressed chunks");
	close(root);
	close(fd);
	check(umount(ROOT) == 0, "unmount the checked indexed cold batch");
	free(expected);
	puts("VM: indexed cold batch falls back to inline compression near the reserve");
}

static void verify_indexed_private_enospc(const char *device)
{
	const off_t offset = CHUNK - 4;
	struct statfs space;
	char data[8];

	check(mount(device, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount indexed two-chunk volume with one replacement budget");
	int root = open_file(ROOT);
	int fd = open(ROOT "/sample", O_RDWR);

	check(fd >= 0 && fstatfs(fd, &space) == 0 && space.f_bavail == 3 &&
	      report_metric(fd, STATS_XATTR, "zstd_extents") == 2,
	      "both extents are compressed and only three blocks are free");
	unsigned long long checks = io_metric(root, "payload_crc_calls");

	check(pwrite(fd, "headtail", 8, offset) == 4 && fsync(fd) == 0 &&
	      io_metric(root, "payload_crc_calls") - checks == 1 &&
	      io_metric(root, "indexed_write_committed_bytes") == 4,
	      "the private prefix exhausts the budget before decoding the next extent");
	check(close(fd) == 0 && close(root) == 0 && umount(ROOT) == 0,
	      "unmount the committed private prefix");
	expect_offline_check(device, "-n", NULL, 0);
	check(mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "remount the private ENOSPC fixture");
	fd = open_file(ROOT "/sample");
	check(pread(fd, data, sizeof(data), offset) == sizeof(data) &&
	      !memcmp(data, "headBBBB", sizeof(data)) &&
	      close(fd) == 0 && umount(ROOT) == 0,
	      "keep the original second extent after the short write");
	puts("VM: indexed private batch exhaustion preserves the unread second extent");
}

static void verify_indexed_write_enospc(void)
{
	struct statfs space;
	struct stat info;
	char data[8];
	int fd;
	const char *device;

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "indexed ENOSPC devtmpfs");
	load("/compressfs.ko", "");
	device = probe_device();
	if (getenv("compressfs_enospc_private")) {
		verify_indexed_private_enospc(device);
		puts("COMPRESSFS_INDEXED_WRITE_ENOSPC_PASS");
		return;
	}
	if (getenv("compressfs_enospc_cold")) {
		verify_indexed_cold_batch_space(device);
		puts("COMPRESSFS_INDEXED_WRITE_ENOSPC_PASS");
		return;
	}
	char *chmod_command[] = {"/mkcompressfs", "--indexed", "chmod",
				 (char *)device, "2", "600", NULL};
	char *chown_command[] = {"/mkcompressfs", "--indexed", "chown",
				 (char *)device, "2", "1234", "2345", NULL};

	run_partition_command(chmod_command);
	check(mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "mount the chmod-only checkpoint pair");
	int metadata_root = open_file(ROOT);

	expect_partition_command(chown_command, 1);
	check(report_metric(metadata_root, STATS_XATTR, "indexed_extended") == 0 &&
	      report_metric(metadata_root, STATS_XATTR, "retained_metadata_bytes") == 4096 &&
	      report_metric(metadata_root, STATS_XATTR, "retained_payload_bytes") == 0 &&
	      report_metric(metadata_root, STATS_XATTR, "free_data_bytes") == 8192 &&
	      close(metadata_root) == 0 && umount(ROOT) == 0,
	      "only the old inode leaf pins space after chmod");
	run_partition_command(chown_command);
	expect_offline_check(device, "-n", NULL, 0);
	check(mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0 &&
	      stat(ROOT "/sample", &info) == 0 && info.st_uid == 1234 && info.st_gid == 2345 &&
	      (info.st_mode & 0777) == 0600 && umount(ROOT) == 0,
	      "mount the offline ownership update with the existing permissions");
	expect_device_maintenance_format(device, "reclaim", "--indexed", NULL, 0);
	expect_offline_check(device, "-n", NULL, 0);
	check(mount(device, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount indexed volume with room for one write checkpoint");
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0 && fstatfs(fd, &space) == 0 && space.f_bavail == 3 &&
	      lseek(fd, CHUNK - 4, SEEK_SET) == CHUNK - 4,
	      "reserve only the payload, extent index, and inode pages");
	check(write(fd, "headtail", 8) == 4 && lseek(fd, 0, SEEK_CUR) == CHUNK &&
	      fstat(fd, &info) == 0 && info.st_size == CHUNK &&
	      fstatfs(fd, &space) == 0 && space.f_bavail == 0,
	      "return the committed prefix and advance only its byte count");
	check(write(fd, "tail", 4) < 0 && errno == ENOSPC &&
	      lseek(fd, 0, SEEK_CUR) == CHUNK && fsync(fd) == 0,
	      "retry reports ENOSPC without advancing the offset");
	int root = open_file(ROOT);
	check(io_metric(root, "indexed_write_commits") == 1 &&
	      io_metric(root, "indexed_write_committed_bytes") == 4,
	      "indexed counters include only the accepted ENOSPC prefix");
	unsigned long long payload_checks = io_metric(root, "payload_crc_calls");

	check(pwrite(fd, "X", 1, 0) < 0 && errno == ENOSPC &&
	      io_metric(root, "payload_crc_calls") == payload_checks,
	      "an impossible partial overwrite never reads the old payload");
	close(root);
	close(fd);
	check(umount(ROOT) == 0 &&
	      mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "remount the indexed ENOSPC fixture");
	fd = open_file(ROOT "/sample");
	check(pread(fd, data, sizeof(data), 0) == sizeof(data) &&
	      !memcmp(data, "seed\0\0\0\0", sizeof(data)) &&
	      pread(fd, data, sizeof(data), CHUNK - 4) == 4 && !memcmp(data, "head", 4),
	      "preserve original data and only the committed prefix after remount");
	close(fd);
	check(umount(ROOT) == 0, "unmount the checked ENOSPC fixture");
	expect_offline_check(device, "-n", NULL, 0);
	expect_device_maintenance_format(device, "reclaim", "--indexed", NULL, 0);
	expect_offline_check(device, "-n", NULL, 0);
	check(mount(device, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "resume a full indexed volume after offline reclaim");
	fd = open(ROOT "/sample", O_RDWR);
	check(fd >= 0 && fstatfs(fd, &space) == 0 && space.f_bavail == 3 &&
	      pwrite(fd, "tail", 4, CHUNK) == 4 && fsync(fd) == 0 &&
	      close(fd) == 0 && umount(ROOT) == 0,
	      "commit the previously rejected suffix in the released space");
	expect_offline_check(device, "-n", NULL, 0);
	check(mount(device, ROOT, "compressfs", MS_RDONLY, "verify_allocations") == 0,
	      "remount the indexed ENOSPC recovery");
	fd = open_file(ROOT "/sample");
	check(fstat(fd, &info) == 0 && info.st_size == CHUNK + 4 &&
	      info.st_uid == 1234 && info.st_gid == 2345 &&
	      pread(fd, data, sizeof(data), CHUNK - 4) == sizeof(data) &&
	      !memcmp(data, "headtail", sizeof(data)) &&
	      close(fd) == 0 && umount(ROOT) == 0,
	      "verify both the original prefix and retried suffix after remount");
	puts("VM: indexed offline reclaim restored writes after ENOSPC");
	puts("COMPRESSFS_INDEXED_WRITE_ENOSPC_PASS");
}

static void verify_indexed_wide(void)
{
	const char *extent_count = getenv("compressfs_indexed_wide_extents");
	check(extent_count != NULL, "read the indexed wide extent count");
	const off_t count = strtoll(extent_count, NULL, 10);
	check(count > 131072 && count < (1LL << 32), "validate the indexed wide extent count");
	const off_t end = count * CHUNK;
	bool compressed = getenv("compressfs_indexed_wide_compressed") != NULL;
	bool permuted = getenv("compressfs_indexed_wide_permuted") != NULL;
	bool batch = getenv("compressfs_indexed_wide_batch") != NULL;
	const off_t batch_start = end + CHUNK;
	const size_t batch_size = 8 * CHUNK;
	unsigned char *batch_data = NULL;

	check(!batch || count <= (1LL << 32) - 9, "reserve logical range for the wide batch");
	const off_t midpoint = (count / 2) * CHUNK;
	const off_t tail = compressed ? end - 2 : (count - 1) * CHUNK;
	const uint64_t mapped = compressed ? (uint64_t)end : (uint64_t)count;
	char marker, pair[2];
	struct stat info;

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "indexed wide devtmpfs");
	load("/compressfs.ko", "");
	const char *device = probe_device();
	uint64_t start = monotonic_ns();

	check(mount(device, ROOT, "compressfs", 0, "verify_allocations") == 0,
	      "mount an indexed volume beyond the v4 extent ceiling");
	printf("VM: indexed mount with %lld extents took %llu ms\n",
	       (long long)count, (unsigned long long)((monotonic_ns() - start) / 1000000));
	int fd = open(ROOT "/sample", O_RDWR);
	int root = open_file(ROOT);
	char report[1536];
	ssize_t report_size = fgetxattr(root, STATS_XATTR, NULL, 0);

	check(report_size > 0 && (size_t)report_size < sizeof(report) &&
	      fgetxattr(root, STATS_XATTR, report, report_size - 1) < 0 && errno == ERANGE &&
	      fgetxattr(root, STATS_XATTR, report, report_size) == report_size,
	      "read the complete large-volume accounting report with an exact buffer");
	report[report_size] = 0;
	check(metric_value(report, "checkpoint_fallback_error") == 0 &&
	      metric_value(report, "mapped_bytes") == mapped &&
	      metric_value(report, "allocated_bytes") == (uint64_t)count * 4096,
	      "large-volume accounting reports the full mapped and allocated sizes");
	unsigned long long compact = io_metric(root, "indexed_sort_compact");
	unsigned long long fallback = io_metric(root, "indexed_sort_fallback");
	check(compact + fallback == (unsigned int)permuted, "record indexed sort path at first mount");
	check(io_metric(root, "indexed_sort_packed") == compact,
	      "compact scratch uses packed records for the wide fixture");
	printf("VM: indexed mount sorts %llu compact, %llu fallback\n", compact, fallback);

	check(fd >= 0 && fstat(fd, &info) == 0 && info.st_blocks == count * 8 &&
	      info.st_size == (compressed ? end : tail + 1) &&
	      report_metric(root, STATS_XATTR, compressed ? "zstd_extents" : "raw_extents") ==
	      (uint64_t)count,
	      "verify allocation and logical size for the indexed wide fixture");
	struct fiemap extent_count_query = { .fm_length = UINT64_MAX };
	unsigned long long count_reads = io_metric(root, "read_windows");
	check(ioctl(fd, FS_IOC_FIEMAP, &extent_count_query) == 0 &&
	      extent_count_query.fm_mapped_extents == (uint32_t)count &&
	      io_metric(root, "read_windows") == count_reads,
	      "full-file FIEMAP reports the verified count without tree reads");
	printf("VM: indexed full-file FIEMAP counted %u mappings without tree reads\n",
	       extent_count_query.fm_mapped_extents);
	if (compressed) {
		check(lseek(fd, midpoint + 1, SEEK_DATA) == midpoint + 1 &&
		      lseek(fd, 0, SEEK_HOLE) == end && io_metric(root, "read_windows") == count_reads,
		      "seek across the dense compressed file without reading the extent tree");
		puts("VM: indexed dense sparse-seek queries needed no extent tree reads");
	}
	check(pread(fd, &marker, 1, midpoint) == 1 && marker == 'M' &&
	      pread(fd, &marker, 1, (count - 1) * CHUNK) == 1 && marker == 'T',
	      "read markers from separate extent branches at the midpoint and end");
	if (compressed) {
		check(pread(fd, pair, sizeof(pair), midpoint - 1) == sizeof(pair) &&
		      !memcmp(pair, "AM", sizeof(pair)) &&
		      !io_metric(root, "decode_workspace_inits"),
		      "decode across the midpoint RLE chunk boundary without Zstd scratch");
		unsigned char *data = malloc(CHUNK);
		uint64_t decoded = io_metric(root, "decode_simple_successes");
		uint64_t elapsed = io_metric(root, "decode_simple_ns");

		check(data != NULL, "allocate compressed scan buffer");
		for (off_t chunk = 0; chunk < 256; chunk++) {
			check(pread(fd, data, CHUNK, chunk * CHUNK) == CHUNK &&
			      data[0] == 'A' && data[CHUNK - 1] == 'A',
			      "read the sequential Rust RLE scan");
		}
		free(data);
		decoded = io_metric(root, "decode_simple_successes") - decoded;
		elapsed = io_metric(root, "decode_simple_ns") - elapsed;
		check(decoded >= 256 && !io_metric(root, "decode_workspace_inits"),
		      "account all 32 MiB of the sequential Rust RLE scan");
		printf("VM: 32 MiB RLE scan recorded %llu native decodes and %llu ns of decoder time\n",
		       (unsigned long long)decoded, (unsigned long long)elapsed);
	}
	uint64_t expected_raw = compressed ? 1 : (uint64_t)count + 1;
	unsigned long long reads = io_metric(root, "read_windows");
	unsigned long long validation = io_metric(root, "indexed_validation_ns");
	unsigned long long merge = io_metric(root, "indexed_retained_merge_ns");
	unsigned long long reserve = io_metric(root, "indexed_claim_reserve_ns");
	unsigned long long stage = io_metric(root, "indexed_claim_stage_ns");
	unsigned long long checkpoint_io = io_metric(root, "checkpoint_io_ns");

	start = monotonic_ns();
	check(pwrite(fd, "N", 1, end) == 1 && fsync(fd) == 0 &&
	      report_metric(root, STATS_XATTR, "raw_extents") == expected_raw,
	      "insert and sync another indexed extent beyond the v4 ceiling");
	printf("VM: indexed wide extent insertion and fsync took %llu ms\n",
	       (unsigned long long)((monotonic_ns() - start) / 1000000));
	reads = io_metric(root, "read_windows") - reads;
	check(reads <= 32, "wide insertion reads the changed paths and namespace only");
	validation = io_metric(root, "indexed_validation_ns") - validation;
	merge = io_metric(root, "indexed_retained_merge_ns") - merge;
	reserve = io_metric(root, "indexed_claim_reserve_ns") - reserve;
	stage = io_metric(root, "indexed_claim_stage_ns") - stage;
	check(merge && reserve && stage && merge + reserve + stage <= validation,
	      "measure disjoint indexed allocation map stages inside validation");
	printf("VM: indexed wide claim reservation %llu ms, claim staging %llu ms\n",
	       reserve / 1000000, stage / 1000000);
	printf("VM: indexed wide validation %llu ms (%llu ms retained merge), checkpoint I/O %llu ms, %llu read windows\n",
	       validation / 1000000, merge / 1000000,
	       (io_metric(root, "checkpoint_io_ns") - checkpoint_io) / 1000000, reads);
	check(pwrite(fd, "U", 1, tail + 1) == 1 && fsync(fd) == 0 &&
	      report_metric(root, STATS_XATTR, "raw_extents") == expected_raw &&
	      report_metric(root, STATS_XATTR, "zstd_extents") == (compressed ? (uint64_t)count : 0) &&
	      report_metric(root, STATS_XATTR, "mapped_bytes") == mapped + (compressed ? 1 : 2),
	      "grow an existing extent and replace its cached accounting");
	if (!compressed) {
		unsigned long long sequence = report_metric(root, STATS_XATTR, "sequence");

		validation = io_metric(root, "indexed_validation_ns");
		start = monotonic_ns();
		check(fchmod(fd, 0600) == 0 &&
		      report_metric(root, STATS_XATTR, "sequence") == sequence + 1,
		      "publish the wide indexed mode change exactly once");
		printf("VM: indexed wide chmod took %llu ms, validation %llu ms\n",
		       (unsigned long long)((monotonic_ns() - start) / 1000000),
		       (io_metric(root, "indexed_validation_ns") - validation) / 1000000);
		check(pwrite(fd, "W", 1, midpoint) == 1 && fsync(fd) == 0 &&
		      report_metric(root, STATS_XATTR, "raw_extents") == expected_raw &&
		      report_metric(root, STATS_XATTR, "mapped_bytes") == mapped + 2,
		      "replace an interior extent without changing allocation counts");
	}
	if (compressed)
		check(symlink("sample", ROOT "/converted-link") == 0 && fsync(root) == 0,
		      "create a symbolic link on the extended-format volume");
	if (batch) {
		unsigned long long sequence = report_metric(root, STATS_XATTR, "sequence");
		unsigned long long calls = io_metric(root, "indexed_validation_calls");

		batch_data = malloc(batch_size);
		check(batch_data != NULL, "allocate the wide indexed batch");
		for (size_t chunk = 0; chunk < 8; chunk++)
			memset(batch_data + chunk * CHUNK, 'a' + chunk, CHUNK);
		validation = io_metric(root, "indexed_validation_ns");
		checkpoint_io = io_metric(root, "checkpoint_io_ns");
		reserve = io_metric(root, "indexed_claim_reserve_ns");
		start = monotonic_ns();
		check(pwrite(fd, batch_data, batch_size, batch_start) == (ssize_t)batch_size &&
		      fsync(fd) == 0, "append and sync a full batch on the wide indexed volume");
		uint64_t elapsed = monotonic_ns() - start;
		check(report_metric(root, STATS_XATTR, "sequence") == sequence + 1 &&
		      io_metric(root, "indexed_validation_calls") == calls + 1,
		      "validate and publish the wide batch once");
		printf("VM: indexed wide batch took %llu ms, %llu validations in %llu ms, claim reservation %llu ms, checkpoint I/O %llu ms\n",
		       (unsigned long long)elapsed / 1000000,
		       io_metric(root, "indexed_validation_calls") - calls,
		       (io_metric(root, "indexed_validation_ns") - validation) / 1000000,
		       (io_metric(root, "indexed_claim_reserve_ns") - reserve) / 1000000,
		       (io_metric(root, "checkpoint_io_ns") - checkpoint_io) / 1000000);
	}
	if (batch) {
		const unsigned long long sequence = report_metric(root, STATS_XATTR, "sequence");
		const unsigned long long mapped_before = report_metric(root, STATS_XATTR, "mapped_bytes");

		validation = io_metric(root, "indexed_validation_ns");
		stage = io_metric(root, "indexed_claim_stage_ns");
		start = monotonic_ns();
		check(mkdir(ROOT "/new-dir", 0755) == 0 &&
		      rename(ROOT "/new-dir", ROOT "/renamed-dir") == 0 &&
		      fsync(root) == 0, "create, rename, and sync a directory on a wide volume");
		uint64_t elapsed = monotonic_ns() - start;
		check(report_metric(root, STATS_XATTR, "sequence") == sequence + 2 &&
		      report_metric(root, STATS_XATTR, "mapped_bytes") == mapped_before,
		      "wide namespace edits preserve mapped data and publish two generations");
		printf("VM: indexed wide mkdir and rename took %llu ms, validation %llu ms, claim staging %llu ms\n",
		       (unsigned long long)elapsed / 1000000,
		       (io_metric(root, "indexed_validation_ns") - validation) / 1000000,
		       (io_metric(root, "indexed_claim_stage_ns") - stage) / 1000000);
	}
	close(root);
	close(fd);
	puts("VM: indexed wide synced mutations complete, verifying both roots on remount");
	check(umount(ROOT) == 0 && mount(device, ROOT, "compressfs", MS_RDONLY,
					"verify_allocations") == 0, "remount the wide indexed fixture");
	root = open_file(ROOT);
	compact = io_metric(root, "indexed_sort_compact");
	fallback = io_metric(root, "indexed_sort_fallback");
	check(!permuted || compact + fallback == 2, "record indexed sorts for both permuted roots");
	check(io_metric(root, "indexed_sort_packed") == compact,
	      "compact scratch uses packed records for both retained roots");
	printf("VM: indexed remount sorts %llu compact, %llu fallback\n", compact, fallback);
	close(root);
	fd = open_file(compressed ? ROOT "/converted-link" : ROOT "/sample");
	check(fstat(fd, &info) == 0 && info.st_size == (batch ? batch_start + (off_t)batch_size : end + 1) &&
	      (compressed || (info.st_mode & 0777) == 0600) &&
	      info.st_blocks == (count + 1 + (batch ? 8 : 0)) * 8 &&
	      pread(fd, &marker, 1, midpoint) == 1 && marker == (compressed ? 'M' : 'W') &&
	      pread(fd, &marker, 1, end) == 1 && marker == 'N' &&
	      pread(fd, pair, sizeof(pair), tail) == sizeof(pair) &&
	      !memcmp(pair, "TU", sizeof(pair)),
	      "verify the midpoint, grown extent, and appended extent after remount");
	if (batch) {
		unsigned char actual[4096];

		check(lseek(fd, end, SEEK_HOLE) == end + 1 &&
		      lseek(fd, end + 1, SEEK_DATA) == batch_start &&
		      lseek(fd, batch_start, SEEK_HOLE) == batch_start + (off_t)batch_size,
		      "seek the sparse gap and extent batch beyond the wide offset");
		check(stat(ROOT "/renamed-dir", &info) == 0 && S_ISDIR(info.st_mode) &&
		      stat(ROOT "/new-dir", &info) < 0 && errno == ENOENT,
		      "verify the wide directory rename after remount");

		for (size_t offset = 0; offset < batch_size; offset += sizeof(actual))
			check(pread(fd, actual, sizeof(actual), batch_start + offset) == sizeof(actual) &&
			      !memcmp(actual, batch_data + offset, sizeof(actual)),
			      "verify every byte of the wide batch after remount");
		free(batch_data);
	}
	close(fd);
	check(umount(ROOT) == 0, "unmount the wide indexed fixture");
	puts("COMPRESSFS_INDEXED_WIDE_PASS");
}

static void verify_v4_extent_limit(void)
{
	const off_t extent_count = 131072;
	const off_t last = (extent_count - 1) * CHUNK;
	const char *device;
	struct stat st;
	unsigned char byte;

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "v4 limit devtmpfs");
	load("/compressfs.ko", "");
	device = probe_device();
	check(mount(device, ROOT, "compressfs", 0, NULL) == 0, "mount v4 extent limit writable");
	list(ROOT, 1 | 2 | 16);
	int fd = open(ROOT "/sample", O_RDWR);

	check(fd >= 0, "open v4 file at the extent limit");
	struct space_stats stats = space_stats(fd);
	check(stats.format == 4 && stats.sequence == 1 && stats.raw == extent_count &&
	      stats.mapped == extent_count && fstat(fd, &st) == 0 &&
	      st.st_size == (extent_count - 1) * CHUNK + 1 &&
	      st.st_blocks == extent_count * 8, "mount the full v4 checkpoint");
	for (off_t index = extent_count / 2; index < extent_count; index += extent_count / 2 - 1)
		check(pread(fd, &byte, 1, index * CHUNK) == 1 && byte == index % 251,
		      "read a marker from the full v4 checkpoint");
	int root = open_file(ROOT);

	check(report_metric(root, STATS_XATTR, "allocatable_data_bytes") >= 4096 &&
	      report_metric(root, STATS_XATTR, "extent_limit") == (unsigned long long)extent_count &&
	      !report_metric(root, STATS_XATTR, "free_extent_slots"),
	      "v4 fixture has free payload blocks and no free extent slots");
	check(pwrite(fd, "X", 1, extent_count * CHUNK) < 0 && errno == ENOSPC &&
	      fstat(fd, &st) == 0 && st.st_size == last + 1 &&
	      space_stats(fd).sequence == 1, "extent exhaustion leaves the old checkpoint intact");
	unsigned long long prepare_ns = io_metric(root, "file_prepare_ns");
	unsigned long long allocation_ns = io_metric(root, "write_allocation_ns");
	unsigned long long allocation_calls = io_metric(root, "write_allocation_calls");

	check(pwrite(fd, "Y", 1, last) == 1 && fsync(fd) == 0,
	      "overwrite an existing extent at the v4 limit");
	check(io_metric(root, "write_allocation_calls") == allocation_calls + 1,
	      "account for the single allocation at the v4 extent limit");
	printf("VM: v4 131072-extent overwrite preparation %llu ns, placement %llu ns\n",
	       io_metric(root, "file_prepare_ns") - prepare_ns,
	       io_metric(root, "write_allocation_ns") - allocation_ns);
	check(fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 0, CHUNK) == 0 &&
	      lseek(fd, 0, SEEK_DATA) == CHUNK &&
	      fstat(fd, &st) == 0 && st.st_blocks == (extent_count - 1) * 8 &&
	      report_metric(root, STATS_XATTR, "free_extent_slots") == 1,
	      "whole-chunk punch frees one extent slot");
	prepare_ns = io_metric(root, "file_prepare_ns");
	check(pwrite(fd, "X", 1, extent_count * CHUNK) == 1 && fsync(fd) == 0 &&
	      fstat(fd, &st) == 0 && st.st_blocks == extent_count * 8 &&
	      !report_metric(root, STATS_XATTR, "free_extent_slots"),
	      "write reuses the freed extent slot");
	printf("VM: v4 131072-extent slot reuse preparation %llu ns\n",
	       io_metric(root, "file_prepare_ns") - prepare_ns);
	check(fchmod(fd, 0600) == 0 && fsync(fd) == 0,
	      "commit attributes over the physically reordered extent table");
	close(root);
	close(fd);
	check(umount(ROOT) == 0, "unmount v4 extent limit");
	check(mount(device, ROOT, "compressfs", MS_RDONLY, NULL) == 0, "remount v4 extent limit");
	fd = open_file(ROOT "/sample");
	stats = space_stats(fd);
	check(stats.sequence == 5 && stats.raw == extent_count &&
	      fstat(fd, &st) == 0 && (st.st_mode & 0777) == 0600 &&
	      stats.logical == extent_count * CHUNK + 1 &&
	      lseek(fd, 0, SEEK_DATA) == CHUNK &&
	      pread(fd, &byte, 1, last) == 1 && byte == 'Y' &&
	      pread(fd, &byte, 1, extent_count * CHUNK) == 1 && byte == 'X',
	      "overwrite, punched hole and new extent persist at the table limit");
	close(fd);
	check(umount(ROOT) == 0, "unmount verified extent-limit overwrite");
	puts("COMPRESSFS_V4_LIMIT_PASS");
}

static void io_probe(const char *mode)
{
	int writing = !strcmp(mode, "write");
	int inject_error = !strcmp(mode, "error");
	struct stat st;
	char byte;
	int fd, root;
	unsigned long long initial_read_bytes;
	const char *device;

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "I/O probe devtmpfs");
	load("/compressfs.ko", "");
	device = probe_device();
	check(stat(device, &st) == 0, "stat I/O probe device");
	check(mount(device, ROOT, "compressfs", writing ? 0 : MS_RDONLY,
		    writing ? NULL : "pair_readahead") == 0,
	      "I/O probe mount");
	fd = open(ROOT "/sample", (writing ? O_WRONLY : O_RDONLY) | O_CLOEXEC);
	check(fd >= 0, "open I/O probe file");
	root = open_file(ROOT);
	initial_read_bytes = io_metric(root, "read_bytes");
	if (!writing)
		check(posix_fadvise(fd, 0, 0, POSIX_FADV_RANDOM) == 0, "isolate the raw extent read");

	if (inject_error) {
		unsigned char across[32], expected[32];

		check(posix_fadvise(fd, CHUNK - 4096, 8192, POSIX_FADV_WILLNEED) == 0 &&
		      io_metric(root, "readahead_pairs") == 1,
		      "failed extent is exercised through paired readahead");
		memset(across, 0xa5, sizeof(across));
		memset(expected, 0xa5, sizeof(expected));
		memset(expected, 'Z', sizeof(expected) / 2);
		check(pread(fd, across, sizeof(across), CHUNK - sizeof(across) / 2) ==
		      sizeof(across) / 2 && !memcmp(across, expected, sizeof(across)),
		      "read returns only the intact prefix before a failed chunk");
		check(pread(fd, &byte, 1, CHUNK) < 0 && errno == EIO, "physical read failure");
		check(pread(fd, &byte, 1, 0) == 1 && byte == 'Z', "intact extent after failed batch");
		check(io_metric(root, "read_errors") > 0, "read failure counted");
		puts("COMPRESSFS_READ_FAULT_PASS");
	} else {
		check(mkdir("/trace", 0700) == 0, "create tracefs mount point");
		check(mount("tracefs", "/trace", "tracefs", 0, NULL) == 0, "tracefs mount");
		trace_setting("/trace/tracing_on", "0");
		trace_setting("/trace/trace", "\n");
		trace_setting("/trace/events/block/block_rq_issue/enable", "1");
		trace_setting("/trace/tracing_on", "1");
		size_t size = writing ? 2 * CHUNK : CHUNK;
		unsigned char *data = malloc(size);

		check(data != NULL, "allocate trace input");
		memset(data, 'Z', size);
		if (writing)
			check(write(fd, data, size) == (ssize_t)size && fsync(fd) == 0, "write and sync raw extent");
		else
			for (size_t offset = 0; offset < CHUNK; offset += 8192)
				check_window(fd, data, CHUNK, offset, 8192);
		free(data);
		trace_setting("/trace/tracing_on", "0");
		verify_block_requests(st.st_rdev, writing);
		trace_setting("/trace/events/block/block_rq_issue/enable", "0");
		check(umount("/trace") == 0, "tracefs unmount");
		puts(writing ? "COMPRESSFS_WRITE_TRACE_PASS" : "COMPRESSFS_IO_TRACE_PASS");
	}
	if (writing) {
		check(io_metric(root, "write_windows") == 3 &&
		      io_metric(root, "write_bytes") == 2 * CHUNK + 2 * 4096 &&
		      io_metric(root, "flush_calls") == 2 &&
		      io_metric(root, "write_ns") > 0 && io_metric(root, "flush_ns") > 0 &&
		      !io_metric(root, "write_errors"), "write and flush counters");
		check(io_metric(root, "file_prepare_calls") == 1 &&
		      io_metric(root, "file_prepare_ns") > 0 &&
		      io_metric(root, "checkpoint_io_calls") == 1 &&
		      io_metric(root, "checkpoint_io_ns") >= io_metric(root, "flush_ns"),
		      "one preparation and one I/O publication for the batched write");
	} else {
		check(io_metric(root, "read_bytes") >= initial_read_bytes + CHUNK &&
		      io_metric(root, "read_windows") > 0 &&
		      io_metric(root, "read_ns") > 0, "read window counters");
		check(io_metric(root, "chunk_cache_misses") > 0 &&
		      !io_metric(root, "decode_attempts"), "raw I/O uses chunk cache without Zstd");
		check(io_metric(root, "payload_crc_calls") == 1 &&
		      io_metric(root, "payload_crc_bytes") == CHUNK &&
		      io_metric(root, "payload_crc_ns") > 0 &&
		      !io_metric(root, "payload_crc_errors"), "one checksum for the successfully read raw extent");
		if (!inject_error) {
			char boundary[2];

			check(posix_fadvise(fd, 0, 0, POSIX_FADV_DONTNEED) == 0 &&
			      posix_fadvise(fd, CHUNK - 4096, 8192, POSIX_FADV_WILLNEED) == 0,
			      "prefetch adjacent checkpointed chunks");
			check(io_metric(root, "readahead_pairs") == 1 &&
			      io_metric(root, "readahead_pair_bytes") == 2 * CHUNK &&
			      io_metric(root, "readahead_pair_ns") &&
			      pread(fd, boundary, sizeof(boundary), CHUNK - 1) == sizeof(boundary) &&
			      boundary[0] == 'Z' && boundary[1] == 'y',
			      "paired checkpointed readahead preserves cross-chunk reads");
		}
	}
	close(root);
	close(fd);
	check(umount(ROOT) == 0, "I/O probe unmount");
	if (inject_error && getenv("compressfs_fsck")) {
		unsigned char *expected = calloc(2, CHUNK);
		int loop;

		check(expected != NULL, "allocate expected salvage contents");
		memset(expected, 'Z', CHUNK);
		expect_offline_check(device, "-n", NULL, 8);
		expect_offline_check(device, "--repair-copy", "/repair.cfs", 1);
		expect_offline_check("/repair.cfs", "-n", NULL, 0);
		expect_offline_check(device, "--salvage-copy", "/fixtures/salvaged.cfs", 1);
		expect_offline_check("/fixtures/salvaged.cfs", "-n", NULL, 0);
		load("/loop.ko", "max_loop=1");
		loop = attach("salvaged.cfs", 0);
		check(mount(LOOP, ROOT, "compressfs", MS_RDONLY, NULL) == 0, "mount salvaged image");
		fd = open_file(ROOT "/sample");
		check(fstat(fd, &st) == 0 && st.st_size == 2 * CHUNK, "salvage preserves file size");
		check(lseek(fd, 0, SEEK_HOLE) == CHUNK &&
		      lseek(fd, CHUNK, SEEK_DATA) < 0 && errno == ENXIO,
		      "salvage replaces the unreadable chunk with a hole");
		for (size_t offset = 0; offset < 2 * CHUNK; offset += 4096)
			check_window(fd, expected, 2 * CHUNK, offset, 4096);
		close(fd);
		check(umount(ROOT) == 0, "unmount salvaged image");
		detach(loop);
		free(expected);
		puts("VM: mounted salvage preserves readable data and exposes a zero-filled hole");
	}
}

int main(void)
{
	int status;
	pid_t child;

	setvbuf(stdout, NULL, _IONBF, 0);
	child = fork();
	check(child >= 0, "fork guest tests");
	if (!child) {
		const char *mode = getenv("compressfs_powercut");
		const char *probe = getenv("compressfs_io_probe");

		if (mode && !strcmp(mode, "indexed-symlink"))
			indexed_symlink_powercut(SYMLINK_COMMIT);
		else if (mode && !strcmp(mode, "indexed-symlink-preflush-fault"))
			indexed_symlink_powercut(SYMLINK_PREFLUSH_FAULT);
		else if (mode && !strcmp(mode, "indexed-symlink-final-fault"))
			indexed_symlink_powercut(SYMLINK_FINAL_FAULT);
		else if (mode && !strcmp(mode, "paged-raw"))
			raw_powercut(false, false);
		else if (mode && !strcmp(mode, "indexed-punch"))
			indexed_punch_powercut(false, false);
		else if (mode && !strcmp(mode, "indexed-punch-preflush-fault"))
			indexed_punch_powercut(true, false);
		else if (mode && !strcmp(mode, "indexed-punch-final-fault"))
			indexed_punch_powercut(true, true);
		else if (mode && !strcmp(mode, "indexed-raw"))
			raw_powercut(false, true);
		if (mode && !strcmp(mode, "paged-unlink"))
			unlink_powercut(false, false);
		if (mode && !strcmp(mode, "indexed-tmpfile"))
			indexed_tmpfile_powercut(false);
		if (mode && !strcmp(mode, "indexed-unlink"))
			unlink_powercut(false, true);
		if (mode && (!strcmp(mode, "paged-create-final-flush-fault") ||
			     !strcmp(mode, "paged-rename-final-flush-fault")))
			paged_namespace_fault(!strcmp(mode, "paged-create-final-flush-fault"));
		if (mode && (!strcmp(mode, "paged-preflush-fault") ||
			     !strcmp(mode, "paged-final-flush-fault") ||
			     !strcmp(mode, "paged-slot-fault") ||
			     !strcmp(mode, "paged-batch-fault") ||
			     !strcmp(mode, "paged-truncate-batch-fault")))
			paged_flush_fault(!strcmp(mode, "paged-final-flush-fault"),
					  !strcmp(mode, "paged-slot-fault"),
					  !strcmp(mode, "paged-batch-fault") ||
					  !strcmp(mode, "paged-truncate-batch-fault"),
					  !strcmp(mode, "paged-truncate-batch-fault"));
		if (mode && (!strcmp(mode, "create-error") || !strcmp(mode, "rename-error")))
			namespace_fault(!strcmp(mode, "rename-error"));
		if (mode && !strcmp(mode, "orphan-recovery-error"))
			orphan_recovery_fault();
		if (mode && !strcmp(mode, "punch-error"))
			punch_fault();
		if (mode) {
			int failed_flush = !strcmp(mode, "flush-error") ? 1 :
					   !strcmp(mode, "final-flush-error") ? 2 : 0;

			powercut(!strcmp(mode, "error") || failed_flush,
				 !strcmp(mode, "reclaim-error"), failed_flush,
				 !strcmp(mode, "sync-final-flush-error"));
		}
		if (probe && (!strcmp(probe, "concurrent") || !strcmp(probe, "concurrent-rw")))
			concurrent_nvme_probe(!strcmp(probe, "concurrent-rw"));
		else if (probe && !strcmp(probe, "paged-cold-after-cut"))
			raw_powercut(true, false);
		else if (probe && !strcmp(probe, "indexed-cold-after-cut"))
			raw_powercut(true, true);
		else if (probe && !strcmp(probe, "paged-unlink-recovered"))
			unlink_powercut(true, false);
		else if (probe && !strcmp(probe, "indexed-tmpfile-recovered"))
			indexed_tmpfile_powercut(true);
		else if (probe && !strcmp(probe, "indexed-unlink-recovered"))
			unlink_powercut(true, true);
		else if (probe && !strcmp(probe, "indexed-symlink-full"))
			indexed_symlink_powercut(SYMLINK_FULL);
		else if (probe && !strcmp(probe, "indexed-symlink-recovered-old"))
			indexed_symlink_powercut(SYMLINK_RECOVER_OLD);
		else if (probe && !strcmp(probe, "indexed-symlink-recovered-new"))
			indexed_symlink_powercut(SYMLINK_RECOVER_NEW);
		else if (probe && !strcmp(probe, "indexed-format"))
			indexed_format_device(false, false);
		else if (probe && !strcmp(probe, "vfio-inspect"))
			inspect_vfio_partition();
		else if (probe && !strcmp(probe, "partition-contention"))
			emulated_partition_contention();
		else if (probe && !strcmp(probe, "indexed-partition-recovered"))
			indexed_format_device(true, false);
		else if (probe && !strcmp(probe, "indexed-partition-in-place"))
			indexed_format_device(true, true);
		else if (probe && !strcmp(probe, "paged-fitrim"))
			paged_fitrim_probe();
		else if (probe && (!strcmp(probe, "trim") || !strcmp(probe, "fitrim")))
			nvme_trim_probe(!strcmp(probe, "fitrim"));
		else if (probe && !strcmp(probe, "indexed-checkpoint-error-payload-overwrite"))
			indexed_payload_replacement_fault(INDEXED_FAULT_OVERWRITE);
		else if (probe && !strcmp(probe, "indexed-checkpoint-error-payload-punch"))
			indexed_payload_replacement_fault(INDEXED_FAULT_PUNCH);
		else if (probe && !strcmp(probe, "indexed-checkpoint-error-payload-truncate"))
			indexed_payload_replacement_fault(INDEXED_FAULT_TRUNCATE);
		else if (probe && (!strcmp(probe, "indexed-checkpoint-error-payload") ||
				   !strcmp(probe, "indexed-checkpoint-error-inode") ||
				   !strcmp(probe, "indexed-checkpoint-error-extent") ||
				   !strcmp(probe, "indexed-checkpoint-error-directory")))
			indexed_checkpoint_contents_read_fault(strcmp(probe, "indexed-checkpoint-error-payload") != 0);
		else if (probe && !strcmp(probe, "indexed-checkpoint-error-0"))
			indexed_checkpoint_read_fault(false);
		else if (probe && !strcmp(probe, "indexed-checkpoint-error-1"))
			indexed_checkpoint_read_fault(true);
		else if (probe && !strcmp(probe, "indexed-overwrite-recovered"))
			verify_recovered_indexed_overwrite();
		else if (probe && !strcmp(probe, "checkpoint-error"))
			checkpoint_read_fault();
		else if (probe && (!strcmp(probe, "paged-checkpoint-error") ||
				  !strcmp(probe, "paged-older-root-error")))
			paged_checkpoint_read_fault();
		else if (probe && !strncmp(probe, "paged-recovered-", sizeof("paged-recovered-") - 1))
			paged_flush_recovered(probe);
		else if (probe && !strcmp(probe, "indexed-mkfs"))
			verify_indexed_mkfs();
		else if (probe && !strcmp(probe, "indexed-decode-cache-fault"))
			verify_indexed_decode_cache_fault();
		else if (probe && !strcmp(probe, "indexed-attributes"))
			verify_indexed_attributes();
		else if (probe && !strncmp(probe, "indexed-attributes-", sizeof("indexed-attributes-") - 1))
			verify_indexed_attribute_fault(strstr(probe, "final") != NULL,
						       strstr(probe, "recovered") != NULL,
						       strstr(probe, "cut") != NULL,
						       strstr(probe, "acl-") != NULL);
		else if (probe && !strcmp(probe, "indexed-salvage"))
			verify_indexed_salvage();
		else if (probe && !strcmp(probe, "indexed-write-enospc"))
			verify_indexed_write_enospc();
		else if (probe && !strcmp(probe, "indexed-wide"))
			verify_indexed_wide();
		else if (probe && !strcmp(probe, "v4-limit"))
			verify_v4_extent_limit();
		else if (probe && (!strcmp(probe, "recovered-published") || !strcmp(probe, "recovered-old")))
			verify_powercut_mount(probe);
		else if (probe)
			io_probe(probe);
		else
			run();
		_exit(0);
	}
	if (waitpid(child, &status, 0) == child && WIFEXITED(status) && !WEXITSTATUS(status))
		puts("COMPRESSFS_VM_PASS");
	else
		puts("COMPRESSFS_VM_FAIL");
	sync();
	reboot(RB_POWER_OFF);
	return 1;
}
