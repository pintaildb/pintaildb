# List and array functions

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers off -->

Functions on LIST and ARRAY values, including lambda functions. The result of each example is shown under it.

| Function | Description |
|---|---|
| [`array_cosine_distance`](#array_cosine_distance) | One minus the cosine similarity of `array1` and `array2`, so identical directions give 0. |
| [`array_cosine_similarity`](#array_cosine_similarity) | The cosine of the angle between `array1` and `array2`: their dot product divided by the product of their lengths. |
| [`array_cross_product`](#array_cross_product) | The cross product of two arrays of length 3, returned as another array of length 3. |
| [`array_distance`](#array_distance) | The Euclidean (straight-line) distance between `array1` and `array2` treated as points. |
| [`array_extract`](#array_extract) | Returns the character of `string` at the 1-based `index`; a negative `index` counts back from the end. |
| [`array_inner_product`](#array_inner_product) | The dot product of `array1` and `array2`: the sum of the products of matching elements. |
| [`array_negative_inner_product`](#array_negative_inner_product) | The dot product of `array1` and `array2` with its sign flipped, useful where a smaller value should mean closer. |
| [`array_pop_back`](#array_pop_back) | Returns the list `arr` without its last element. |
| [`array_pop_front`](#array_pop_front) | Returns the list `arr` without its first element. |
| [`array_push_front`](#array_push_front) | Prepends the element `e` to the start of the list `arr`. |
| [`array_to_string`](#array_to_string) | Casts the elements of `arr` to VARCHAR and concatenates them, separated by `sep`. |
| [`array_to_string_comma_default`](#array_to_string_comma_default) | Casts the elements of `arr` to VARCHAR and concatenates them, separated by `sep` (default `','`). |
| [`array_value`](#array_value) | Builds a fixed-size `ARRAY` from its arguments, one element per argument. |
| [`flatten`](#flatten) | Joins the inner lists of `nested_list` into a single list, removing one level of nesting. |
| [`generate_series`](#generate_series) | Returns a list counting from `start` to `stop`, including `stop` when it is reached, in increments of `step` (default 1). |
| [`generate_subscripts`](#generate_subscripts) | Returns one row for each subscript (1, 2, ...) of dimension `dim` (default 1) of the list `arr`. |
| [`list_aggregate`](#list_aggregate) | Runs the aggregate named by `function_name` over the elements of `list` and returns its result. |
| [`list_any_value`](#list_any_value) | Returns the first non-NULL element of `l`. |
| [`list_append`](#list_append) | Appends the element `e` to the end of the list `l`. |
| [`list_approx_count_distinct`](#list_approx_count_distinct) | Returns the approximate number of distinct non-NULL elements of `l`, using HyperLogLog. |
| [`list_avg`](#list_avg) | Returns the average of the non-NULL elements of `l`. |
| [`list_bit_and`](#list_bit_and) | Returns the bitwise AND of the elements of `l`. |
| [`list_bit_or`](#list_bit_or) | Returns the bitwise OR of the elements of `l`. |
| [`list_bit_xor`](#list_bit_xor) | Returns the bitwise XOR of the elements of `l`. |
| [`list_bool_and`](#list_bool_and) | Returns TRUE if every non-NULL element of `l` is TRUE, otherwise FALSE. |
| [`list_bool_or`](#list_bool_or) | Combines the `BOOLEAN` elements of `l` with logical OR: `true` if at least one is `true`, `false` if none is. |
| [`list_contains`](#list_contains) | Tests whether `list` holds `element`, returning `true` or `false`. |
| [`list_cosine_distance`](#list_cosine_distance) | One minus the cosine similarity of `list1` and `list2`, so lists pointing the same way give 0. |
| [`list_cosine_similarity`](#list_cosine_similarity) | The cosine of the angle between `list1` and `list2`: their dot product divided by the product of their lengths. |
| [`list_count`](#list_count) | Returns the number of non-NULL elements of `l`. |
| [`list_distance`](#list_distance) | The Euclidean (straight-line) distance between the points whose coordinates are `list1` and `list2`. |
| [`list_distinct`](#list_distinct) | Returns `list` with duplicates and `NULL` elements removed, keeping the first occurrence of each value. |
| [`list_entropy`](#list_entropy) | Returns the log-2 entropy of the elements of `l`. |
| [`list_extract`](#list_extract) | Returns the element of `list` at the 1-based `index`; a negative `index` counts back from the end. |
| [`list_filter`](#list_filter) | Returns the elements of `list` for which `lambda` is `true`, in their original order; elements where it is `false` or `NULL` are dropped. |
| [`list_first`](#list_first) | Returns the first element of `l`, NULL or not. |
| [`list_grade_up`](#list_grade_up) | Returns the 1-based positions of the elements of `list` in the order a sort would put them, instead of the values themselves. |
| [`list_has_all`](#list_has_all) | `true` when every element of `list2` also appears in `list1`, ignoring `NULL` elements. |
| [`list_has_any`](#list_has_any) | `true` when `list1` and `list2` share at least one element, ignoring `NULL` elements. |
| [`list_histogram`](#list_histogram) | Returns a map from each distinct non-NULL element of `l` to the number of times it occurs. |
| [`list_inner_product`](#list_inner_product) | The dot product of `list1` and `list2`: the sum of the products of matching elements. |
| [`list_intersect`](#list_intersect) | Returns the elements found in both `list1` and `list2`, each once. |
| [`list_kurtosis`](#list_kurtosis) | The sample excess kurtosis (Fisher's definition, bias-corrected) of the elements of `l`. |
| [`list_kurtosis_pop`](#list_kurtosis_pop) | Returns the excess kurtosis (Fisher's definition) of the elements of `l`, without bias correction. |
| [`list_last`](#list_last) | Returns the last element of `l`, NULL or not. |
| [`list_mad`](#list_mad) | Returns the median absolute deviation of the elements of `l`. |
| [`list_max`](#list_max) | Returns the largest element of `l`. |
| [`list_median`](#list_median) | Returns the median of the elements of `l`. |
| [`list_min`](#list_min) | Returns the smallest element of `l`. |
| [`list_mode`](#list_mode) | Returns the most frequent element of `l`. |
| [`list_negative_inner_product`](#list_negative_inner_product) | The dot product of `list1` and `list2` with its sign flipped. |
| [`list_position`](#list_position) | The 1-based position of the first occurrence of `element` in `list`, or `NULL` when it does not occur. |
| [`list_prepend`](#list_prepend) | Prepends the element `e` to the start of the list `l`. |
| [`list_product`](#list_product) | Returns the product of the elements of `l`. |
| [`list_reduce`](#list_reduce) | Folds `list` into one value: `lambda` is called with the running result and the next element, and its result becomes the new running result. |
| [`list_resize`](#list_resize) | Returns `list` cut or padded to exactly `size` elements. |
| [`list_reverse`](#list_reverse) | Reverses the order of the elements of the list `l`. |
| [`list_reverse_sort`](#list_reverse_sort) | Returns `list` sorted from largest to smallest. |
| [`list_select`](#list_select) | Picks elements of `value_list` by position: the result holds, in order, the element at each 1-based position given in `index_list`. |
| [`list_sem`](#list_sem) | Returns the standard error of the mean of the elements of `l`. |
| [`list_skewness`](#list_skewness) | Returns the skewness of the elements of `l`. |
| [`list_slice`](#list_slice) | Returns the part of `list` from position `begin` to position `end`, both included and 1-based; negative positions count from the end. |
| [`list_sort`](#list_sort) | Returns `list` in sorted order. |
| [`list_stddev_pop`](#list_stddev_pop) | Returns the population standard deviation of the elements of `l`. |
| [`list_stddev_samp`](#list_stddev_samp) | Returns the sample standard deviation of the elements of `l`. |
| [`list_string_agg`](#list_string_agg) | Concatenates the elements of `l` as strings, separated by commas. |
| [`list_sum`](#list_sum) | Returns the sum of the elements of `l`. |
| [`list_transform`](#list_transform) | Applies `lambda` to each element of `list` and returns the list of results, whose element type is the lambda's result type. |
| [`list_unique`](#list_unique) | The number of distinct non-`NULL` values in `list`. |
| [`list_value`](#list_value) | Builds a `LIST` from its arguments, one element per argument. |
| [`list_var_pop`](#list_var_pop) | Returns the population variance of the elements of `l`. |
| [`list_var_samp`](#list_var_samp) | Returns the sample variance of the elements of `l`. |
| [`list_where`](#list_where) | Keeps the elements of `value_list` whose matching entry in `mask_list` is `true`, dropping the rest. |
| [`list_zip`](#list_zip) | Combines the lists `list_1`, ... |
| [`range`](#range) | Returns a list counting from `start` up to but not including `stop`, in increments of `step` (default 1). |
| [`unpivot_list`](#unpivot_list) | Builds a `LIST` from its arguments, like `list_value`. |

## array_cosine_distance

```text
array_cosine_distance(array1 DOUBLE[ANY], array2 DOUBLE[ANY]) → DOUBLE
array_cosine_distance(array1 FLOAT[ANY], array2 FLOAT[ANY]) → FLOAT
```

One minus the cosine similarity of `array1` and `array2`, so identical directions give 0. Both arrays must have the same size, and a `NULL` element is an error.

```sql
SELECT array_cosine_distance(array_value(1.0, 1.0), array_value(1.0, 0.0));
```

```text
0.29289321881345254
```

## array_cosine_similarity

```text
array_cosine_similarity(array1 DOUBLE[ANY], array2 DOUBLE[ANY]) → DOUBLE
array_cosine_similarity(array1 FLOAT[ANY], array2 FLOAT[ANY]) → FLOAT
```

The cosine of the angle between `array1` and `array2`: their dot product divided by the product of their lengths. Both arrays must have the same size, and a `NULL` element is an error.

```sql
SELECT array_cosine_similarity(array_value(1.0, 1.0), array_value(1.0, 0.0));
```

```text
0.7071067811865475
```

## array_cross_product

```text
array_cross_product(array1 DOUBLE[3], array2 DOUBLE[3]) → DOUBLE[3]
array_cross_product(array1 FLOAT[3], array2 FLOAT[3]) → FLOAT[3]
```

The cross product of two arrays of length 3, returned as another array of length 3. A `NULL` element in either array is an error.

```sql
SELECT array_cross_product(
    array_value(1.0, 0.0, 0.0), array_value(0.0, 1.0, 0.0)
);
```

```text
[0.0, 0.0, 1.0]
```

## array_distance

```text
array_distance(array1 DOUBLE[ANY], array2 DOUBLE[ANY]) → DOUBLE
array_distance(array1 FLOAT[ANY], array2 FLOAT[ANY]) → FLOAT
```

The Euclidean (straight-line) distance between `array1` and `array2` treated as points. Both arrays must have the same size, and a `NULL` element is an error.

```sql
SELECT array_distance(array_value(1.0, 2.0), array_value(4.0, 6.0));
```

```text
5.0
```

## array_extract

```text
array_extract(list T[], index BIGINT) → T
array_extract(string VARCHAR, index BIGINT) → VARCHAR
array_extract(struct STRUCT, entry VARCHAR) → ANY
array_extract(tuple TUPLE, index BIGINT) → ANY
```

Returns the character of `string` at the 1-based `index`; a negative `index` counts back from the end. An index past the end gives an empty string.

```sql
SELECT array_extract('sunflower', 4);
```

```text
f
```

## array_inner_product

```text
array_inner_product(array1 FLOAT[ANY], array2 FLOAT[ANY]) → FLOAT
array_inner_product(array1 DOUBLE[ANY], array2 DOUBLE[ANY]) → DOUBLE
```

The dot product of `array1` and `array2`: the sum of the products of matching elements. Both arrays must have the same size, and a `NULL` element is an error.

Also: `array_dot_product`.

```sql
SELECT array_inner_product(
    array_value(1.0, 2.0, 3.0), array_value(4.0, 0.5, 2.0)
);
```

```text
11.0
```

## array_negative_inner_product

```text
array_negative_inner_product(array1 DOUBLE[ANY], array2 DOUBLE[ANY]) → DOUBLE
array_negative_inner_product(array1 FLOAT[ANY], array2 FLOAT[ANY]) → FLOAT
```

The dot product of `array1` and `array2` with its sign flipped, useful where a smaller value should mean closer. Both arrays must have the same size, and a `NULL` element is an error.

Also: `array_negative_dot_product`.

```sql
SELECT array_negative_inner_product(
    array_value(1.0, 2.0, 3.0), array_value(4.0, 0.5, 2.0)
);
```

```text
-11.0
```

## array_pop_back

```text
array_pop_back(arr)
```

Returns the list `arr` without its last element.

```sql
SELECT array_pop_back([1, 2, 3]);
```

```text,no-check
[1, 2]
```

## array_pop_front

```text
array_pop_front(arr)
```

Returns the list `arr` without its first element.

```sql
SELECT array_pop_front([1, 2, 3]);
```

```text,no-check
[2, 3]
```

## array_push_front

```text
array_push_front(arr, e)
```

Prepends the element `e` to the start of the list `arr`. Same as `list_prepend`, with the arguments in the other order.

```sql
SELECT array_push_front([2, 3], 1);
```

```text,no-check
[1, 2, 3]
```

## array_to_string

```text
array_to_string(arr, sep)
```

Casts the elements of `arr` to VARCHAR and concatenates them, separated by `sep`. `NULL` elements are skipped, and an empty list gives an empty string.

```sql
SELECT array_to_string([1, 2, 3], '-');
```

```text,no-check
1-2-3
```

```sql
SELECT array_to_string(['a', NULL, 'c'], ', ');
```

```text,no-check
a, c
```

## array_to_string_comma_default

```text
array_to_string_comma_default(arr, sep)
```

Casts the elements of `arr` to VARCHAR and concatenates them, separated by `sep` (default `','`). `NULL` elements are skipped, and an empty list gives an empty string.

```sql
SELECT array_to_string_comma_default([1, 2, 3]);
```

```text,no-check
1,2,3
```

```sql
SELECT array_to_string_comma_default(['a', 'b'], ' | ');
```

```text,no-check
a | b
```

## array_value

```text
array_value() → ARRAY
```

Builds a fixed-size `ARRAY` from its arguments, one element per argument.

```sql
SELECT array_value(0.5, 1.5);
```

```text
[0.5, 1.5]
```

## flatten

```text
flatten(nested_list T[][]) → T[]
```

Joins the inner lists of `nested_list` into a single list, removing one level of nesting. `NULL` inner lists are skipped.

```sql
SELECT flatten([['a'], NULL, ['b', 'c']]);
```

```text
[a, b, c]
```

## generate_series

```text
generate_series(start TIMESTAMP WITH TIME ZONE, stop TIMESTAMP WITH TIME ZONE, step INTERVAL) → TIMESTAMP WITH TIME ZONE[]
generate_series(start TIMESTAMP, stop TIMESTAMP, step INTERVAL) → TIMESTAMP[]
generate_series(start BIGINT, stop BIGINT, step BIGINT) → BIGINT[]
generate_series(start BIGINT, stop BIGINT) → BIGINT[]
generate_series(stop BIGINT) → BIGINT[]
```

Returns a list counting from `start` to `stop`, including `stop` when it is reached, in increments of `step` (default 1). With one argument, counts from 0.

```sql
SELECT generate_series(1, 10, 4);
```

```text,no-check
[1, 5, 9]
```

## generate_subscripts

```text
generate_subscripts(arr, dim)
```

Returns one row for each subscript (1, 2, ...) of dimension `dim` (default 1) of the list `arr`. Only dimension 1 is supported.

```sql
SELECT generate_subscripts([4, 5, 6], 1);
```

```text,no-check
1
2
3
```

## list_aggregate

```text
list_aggregate(list ANY[], function_name VARCHAR) → ANY
```

Runs the aggregate named by `function_name` over the elements of `list` and returns its result. Extra arguments are passed on to the aggregate.

Also: `array_aggregate`, `list_aggr`, `array_aggr`, `aggregate`.

```sql
SELECT list_aggregate([4, 9, NULL], 'sum');
```

```text
13
```

## list_any_value

```text
list_any_value(l)
```

Returns the first non-NULL element of `l`.

```sql
SELECT list_any_value([NULL, 7, 8]);
```

```text,no-check
7
```

## list_append

```text
list_append(l, e)
```

Appends the element `e` to the end of the list `l`. A NULL `l` is treated as an empty list.

Also: `array_append`, `array_push_back`.

```sql
SELECT list_append([1, 2], 3);
```

```text,no-check
[1, 2, 3]
```

## list_approx_count_distinct

```text
list_approx_count_distinct(l)
```

Returns the approximate number of distinct non-NULL elements of `l`, using HyperLogLog.

```sql
SELECT list_approx_count_distinct([1, 2, 2, 3, NULL]);
```

```text,no-check
3
```

## list_avg

```text
list_avg(l)
```

Returns the average of the non-NULL elements of `l`.

```sql
SELECT list_avg([1, 2, 3, 4]);
```

```text,no-check
2.5
```

## list_bit_and

```text
list_bit_and(l)
```

Returns the bitwise AND of the elements of `l`.

```sql
SELECT list_bit_and([7, 3, 11]);
```

```text,no-check
3
```

## list_bit_or

```text
list_bit_or(l)
```

Returns the bitwise OR of the elements of `l`.

```sql
SELECT list_bit_or([1, 2, 4]);
```

```text,no-check
7
```

## list_bit_xor

```text
list_bit_xor(l)
```

Returns the bitwise XOR of the elements of `l`.

```sql
SELECT list_bit_xor([1, 3, 4]);
```

```text,no-check
6
```

## list_bool_and

```text
list_bool_and(l)
```

Returns TRUE if every non-NULL element of `l` is TRUE, otherwise FALSE.

```sql
SELECT list_bool_and([true, true, false]);
```

```text,no-check
false
```

## list_bool_or

```text
list_bool_or(l)
```

Combines the `BOOLEAN` elements of `l` with logical OR: `true` if at least one is `true`, `false` if none is. `NULL` elements are skipped; an empty or all-`NULL` list gives `NULL`.

```sql
SELECT list_bool_or([false, NULL, true]);
```

```text,no-check
true
```

## list_contains

```text
list_contains(list T[], element T) → BOOLEAN
```

Tests whether `list` holds `element`, returning `true` or `false`. Gives `NULL` when `list` or `element` is `NULL`, except that an empty list always gives `false`.

Also: `array_contains`, `list_has`, `array_has`.

```sql
SELECT list_contains(['tea', 'coffee'], 'coffee');
```

```text
true
```

## list_cosine_distance

```text
list_cosine_distance(list1 DOUBLE[], list2 DOUBLE[]) → DOUBLE
list_cosine_distance(list1 FLOAT[], list2 FLOAT[]) → FLOAT
```

One minus the cosine similarity of `list1` and `list2`, so lists pointing the same way give 0. Both lists must have the same length.

```sql
SELECT list_cosine_distance([1.0, 0.0], [0.0, 1.0]);
```

```text
1.0
```

## list_cosine_similarity

```text
list_cosine_similarity(list1 DOUBLE[], list2 DOUBLE[]) → DOUBLE
list_cosine_similarity(list1 FLOAT[], list2 FLOAT[]) → FLOAT
```

The cosine of the angle between `list1` and `list2`: their dot product divided by the product of their lengths. Both lists must have the same length.

```sql
SELECT list_cosine_similarity([3, 4], [4, 3]);
```

```text
0.96
```

## list_count

```text
list_count(l)
```

Returns the number of non-NULL elements of `l`.

```sql
SELECT list_count([1, NULL, 3]);
```

```text,no-check
2
```

## list_distance

```text
list_distance(list1 DOUBLE[], list2 DOUBLE[]) → DOUBLE
list_distance(list1 FLOAT[], list2 FLOAT[]) → FLOAT
```

The Euclidean (straight-line) distance between the points whose coordinates are `list1` and `list2`. Both lists must have the same length.

```sql
SELECT list_distance([0, 0], [6, 8]);
```

```text
10.0
```

## list_distinct

```text
list_distinct(list T[]) → T[]
```

Returns `list` with duplicates and `NULL` elements removed, keeping the first occurrence of each value.

Also: `array_distinct`.

```sql
SELECT list_distinct(['b', 'a', NULL, 'b']);
```

```text
[b, a]
```

## list_entropy

```text
list_entropy(l)
```

Returns the log-2 entropy of the elements of `l`.

```sql
SELECT list_entropy([1, 1, 2, 2]);
```

```text,no-check
1.0
```

## list_extract

```text
list_extract(string VARCHAR, index BIGINT) → VARCHAR
list_extract(list T[], index BIGINT) → T
```

Returns the element of `list` at the 1-based `index`; a negative `index` counts back from the end. An index outside the list gives `NULL`.

Also: `list_element`.

```sql
SELECT list_extract(['x', 'y', 'z'], 2);
```

```text
y
```

## list_filter

```text
list_filter(list ANY[], lambda LAMBDA) → ANY[]
```

Returns the elements of `list` for which `lambda` is `true`, in their original order; elements where it is `false` or `NULL` are dropped. A two-parameter lambda also receives the 1-based index.

Also: `array_filter`, `filter`.

```sql
SELECT list_filter([1, NULL, 5, 8], lambda x: x > 2);
```

```text
[5, 8]
```

## list_first

```text
list_first(l)
```

Returns the first element of `l`, NULL or not.

```sql
SELECT list_first([1, 2, 3]);
```

```text,no-check
1
```

```sql
SELECT list_first([NULL, 2, 3]);
```

```text,no-check
NULL
```

## list_grade_up

```text
list_grade_up(list ANY[]) → BIGINT[]
list_grade_up(list ANY[], sort_order VARCHAR) → BIGINT[]
list_grade_up(list ANY[], sort_order VARCHAR, null_order VARCHAR) → BIGINT[]
```

Returns the 1-based positions of the elements of `list` in the order a sort would put them, instead of the values themselves. Takes the same `sort_order` and `null_order` options as `list_sort`.

Also: `array_grade_up`, `grade_up`.

```sql
SELECT list_grade_up([30, 10, 20]);
```

```text
[2, 3, 1]
```

## list_has_all

```text
list_has_all(list1 T[], list2 T[]) → BOOLEAN
```

`true` when every element of `list2` also appears in `list1`, ignoring `NULL` elements.

Also: `array_has_all`.

```sql
SELECT list_has_all([1, 2, 3], [3, 1]);
```

```text
true
```

## list_has_any

```text
list_has_any(list1 T[], list2 T[]) → BOOLEAN
```

`true` when `list1` and `list2` share at least one element, ignoring `NULL` elements.

Also: `array_has_any`.

```sql
SELECT list_has_any(['x', 'y'], ['y', 'z']);
```

```text
true
```

## list_histogram

```text
list_histogram(l)
```

Returns a map from each distinct non-NULL element of `l` to the number of times it occurs.

```sql
SELECT list_histogram([1, 1, 2, 5]);
```

```text,no-check
{1=2, 2=1, 5=1}
```

## list_inner_product

```text
list_inner_product(list1 FLOAT[], list2 FLOAT[]) → FLOAT
list_inner_product(list1 DOUBLE[], list2 DOUBLE[]) → DOUBLE
```

The dot product of `list1` and `list2`: the sum of the products of matching elements. Both lists must have the same length.

Also: `list_dot_product`.

```sql
SELECT list_inner_product([2, 3], [4, 5]);
```

```text
23.0
```

## list_intersect

```text
list_intersect(list1 T[], list2 T[]) → T[]
```

Returns the elements found in both `list1` and `list2`, each once. `NULL` elements are left out.

Also: `array_intersect`.

```sql
SELECT list_intersect(['red', 'blue', 'red'], ['blue', 'red', 'green']);
```

```text
[red, blue]
```

## list_kurtosis

```text
list_kurtosis(l)
```

The sample excess kurtosis (Fisher's definition, bias-corrected) of the elements of `l`. `NULL` elements are skipped; with fewer than four values, or no spread, the result is `NULL`.

```sql
SELECT list_kurtosis([1, 2, 3, 4, 10]);
```

```text,no-check
3.152000000000001
```

## list_kurtosis_pop

```text
list_kurtosis_pop(l)
```

Returns the excess kurtosis (Fisher's definition) of the elements of `l`, without bias correction.

```sql
SELECT list_kurtosis_pop([1, 2, 3, 4, 10]);
```

```text,no-check
-0.21199999999999974
```

## list_last

```text
list_last(l)
```

Returns the last element of `l`, NULL or not.

```sql
SELECT list_last([1, 2, 3]);
```

```text,no-check
3
```

```sql
SELECT list_last([1, 2, NULL]);
```

```text,no-check
NULL
```

## list_mad

```text
list_mad(l)
```

Returns the median absolute deviation of the elements of `l`. NULL elements are ignored.

```sql
SELECT list_mad([1, 2, 3, 4, 10]);
```

```text,no-check
1.0
```

## list_max

```text
list_max(l)
```

Returns the largest element of `l`. NULL elements are ignored.

```sql
SELECT list_max([3, 7, NULL, 1]);
```

```text,no-check
7
```

## list_median

```text
list_median(l)
```

Returns the median of the elements of `l`. NULL elements are ignored; for an even count of numeric or date/time values, the two middle values are averaged.

```sql
SELECT list_median([1, 2, 3, 10]);
```

```text,no-check
2.5
```

## list_min

```text
list_min(l)
```

Returns the smallest element of `l`. NULL elements are ignored.

```sql
SELECT list_min([3, 7, NULL, 1]);
```

```text,no-check
1
```

## list_mode

```text
list_mode(l)
```

Returns the most frequent element of `l`. NULL elements are ignored.

```sql
SELECT list_mode([1, 2, 2, 3]);
```

```text,no-check
2
```

## list_negative_inner_product

```text
list_negative_inner_product(list1 FLOAT[], list2 FLOAT[]) → FLOAT
list_negative_inner_product(list1 DOUBLE[], list2 DOUBLE[]) → DOUBLE
```

The dot product of `list1` and `list2` with its sign flipped. Both lists must have the same length.

Also: `list_negative_dot_product`.

```sql
SELECT list_negative_inner_product([2, 3], [4, 5]);
```

```text
-23.0
```

## list_position

```text
list_position(list T[], element T) → INTEGER
```

The 1-based position of the first occurrence of `element` in `list`, or `NULL` when it does not occur. A `NULL` `element` matches the first `NULL` in the list.

Also: `list_indexof`, `array_position`, `array_indexof`.

```sql
SELECT list_position([5, 7, 5], 5);
```

```text
1
```

## list_prepend

```text
list_prepend(e, l)
```

Prepends the element `e` to the start of the list `l`. A NULL `l` is treated as an empty list.

Also: `array_prepend`.

```sql
SELECT list_prepend(1, [2, 3]);
```

```text,no-check
[1, 2, 3]
```

## list_product

```text
list_product(l)
```

Returns the product of the elements of `l`.

```sql
SELECT list_product([2, 3, 4]);
```

```text,no-check
24.0
```

## list_reduce

```text
list_reduce(list ANY[], lambda LAMBDA) → ANY
list_reduce(list ANY[], lambda LAMBDA, initial_value ANY) → ANY
```

Folds `list` into one value: `lambda` is called with the running result and the next element, and its result becomes the new running result. The fold starts from `initial_value` when given, otherwise from the first element; an empty list without `initial_value` is an error.

Also: `array_reduce`, `reduce`.

```sql
SELECT list_reduce([2, 3, 4], lambda acc, x: acc * x);
```

```text
24
```

## list_resize

```text
list_resize(list ANY[], size ANY) → ANY[]
list_resize(list ANY[], size ANY, value ANY) → ANY[]
```

Returns `list` cut or padded to exactly `size` elements. Added elements are set to `value`, or to `NULL` when `value` is not given.

Also: `array_resize`.

```sql
SELECT list_resize(['a', 'b'], 4, 'z');
```

```text
[a, b, z, z]
```

## list_reverse

```text
list_reverse(l)
```

Reverses the order of the elements of the list `l`.

Also: `array_reverse`.

```sql
SELECT list_reverse([1, 2, NULL, 4]);
```

```text,no-check
[4, NULL, 2, 1]
```

## list_reverse_sort

```text
list_reverse_sort(list ANY[]) → ANY[]
list_reverse_sort(list ANY[], null_order VARCHAR) → ANY[]
```

Returns `list` sorted from largest to smallest. `null_order` sets where `NULL`s go.

Also: `array_reverse_sort`.

```sql
SELECT list_reverse_sort(['pear', 'apple', 'fig']);
```

```text
[pear, fig, apple]
```

## list_select

```text
list_select(value_list T[], index_list BIGINT[]) → T[]
```

Picks elements of `value_list` by position: the result holds, in order, the element at each 1-based position given in `index_list`. A position past the end gives `NULL`; a `NULL` inside `index_list` is an error.

Also: `array_select`.

```sql
SELECT list_select(['a', 'b', 'c'], [2, 2, 1]);
```

```text
[b, b, a]
```

## list_sem

```text
list_sem(l)
```

Returns the standard error of the mean of the elements of `l`.

```sql
SELECT list_sem([1, 2, 3, 4]);
```

```text,no-check
0.5590169943749475
```

## list_skewness

```text
list_skewness(l)
```

Returns the skewness of the elements of `l`.

```sql
SELECT list_skewness([1, 2, 3, 10]);
```

```text,no-check
1.763632614803888
```

## list_slice

```text
list_slice(list ANY, begin ANY, end ANY) → ANY
list_slice(list ANY, begin ANY, end ANY, step BIGINT) → ANY
```

- `list_slice(list ANY, begin ANY, end ANY) → ANY`: Returns the part of `list` from position `begin` to position `end`, both included and 1-based; negative positions count from the end. Also works on strings, returning a substring. A `NULL` `begin` or `end` gives `NULL`; a `begin` of 0 is treated as 1.
- `list_slice(list ANY, begin ANY, end ANY, step BIGINT) → ANY`: Like the three-argument form, but takes every `step`-th element between `begin` and `end`. A negative `step` walks backwards.

Also: `array_slice`.

```sql
SELECT list_slice([4, 5, 6], 2, 3);
```

```text
[5, 6]
```

```sql
SELECT list_slice([1, 2, 3, 4, 5, 6], 1, 6, 2);
```

```text
[1, 3, 5]
```

## list_sort

```text
list_sort(list ANY[]) → ANY[]
list_sort(list ANY[], sort_order VARCHAR) → ANY[]
list_sort(list ANY[], sort_order VARCHAR, null_order VARCHAR) → ANY[]
```

Returns `list` in sorted order. `sort_order` is `'ASC'` (the default) or `'DESC'`; `null_order` is `'NULLS FIRST'` or `'NULLS LAST'`.

Also: `array_sort`.

```sql
SELECT list_sort([3, NULL, 1], 'DESC');
```

```text
[3, 1, NULL]
```

## list_stddev_pop

```text
list_stddev_pop(l)
```

Returns the population standard deviation of the elements of `l`.

```sql
SELECT list_stddev_pop([2, 4, 4, 4, 5, 5, 7, 9]);
```

```text,no-check
2.0
```

## list_stddev_samp

```text
list_stddev_samp(l)
```

Returns the sample standard deviation of the elements of `l`.

```sql
SELECT list_stddev_samp([1, 2, 3, 4]);
```

```text,no-check
1.2909944487358056
```

## list_string_agg

```text
list_string_agg(l)
```

Concatenates the elements of `l` as strings, separated by commas. NULL elements are skipped.

```sql
SELECT list_string_agg(['a', 'b', 'c']);
```

```text,no-check
a,b,c
```

```sql
SELECT list_string_agg(['a', NULL, 'c']);
```

```text,no-check
a,c
```

## list_sum

```text
list_sum(l)
```

Returns the sum of the elements of `l`. NULL elements are ignored; an empty list gives NULL.

```sql
SELECT list_sum([1, 2, 3]);
```

```text,no-check
6
```

```sql
SELECT list_sum([1, NULL, 3]);
```

```text,no-check
4
```

## list_transform

```text
list_transform(list ANY[], lambda LAMBDA) → ANY[]
```

Applies `lambda` to each element of `list` and returns the list of results, whose element type is the lambda's result type. A two-parameter lambda also receives the 1-based index.

Also: `array_transform`, `list_apply`, `array_apply`, `apply`.

```sql
SELECT list_transform(['ab', 'c'], lambda s: length(s));
```

```text
[2, 1]
```

## list_unique

```text
list_unique(list ANY[]) → UBIGINT
```

The number of distinct non-`NULL` values in `list`.

Also: `array_unique`.

```sql
SELECT list_unique(['b', 'a', NULL, 'b']);
```

```text
2
```

## list_value

```text
list_value() → "NULL"[]
list_value(value T) → T[]
```

Builds a `LIST` from its arguments, one element per argument.

Also: `list_pack`.

```sql
SELECT list_value('north', 'south');
```

```text
[north, south]
```

## list_var_pop

```text
list_var_pop(l)
```

Returns the population variance of the elements of `l`.

```sql
SELECT list_var_pop([2, 4, 4, 4, 5, 5, 7, 9]);
```

```text,no-check
4.0
```

## list_var_samp

```text
list_var_samp(l)
```

Returns the sample variance of the elements of `l`.

```sql
SELECT list_var_samp([1, 2, 3, 4]);
```

```text,no-check
1.6666666666666667
```

## list_where

```text
list_where(value_list T[], mask_list BOOLEAN[]) → T[]
```

Keeps the elements of `value_list` whose matching entry in `mask_list` is `true`, dropping the rest. A `NULL` inside `mask_list` is an error.

Also: `array_where`.

```sql
SELECT list_where(['a', 'b', 'c'], [false, true, true]);
```

```text
[b, c]
```

## list_zip

```text
list_zip() → STRUCT[]
```

Combines the lists `list_1`, ... element by element into one list of unnamed structs, where the i-th struct holds the i-th element of each list. Shorter lists are padded with `NULL` up to the longest one, unless `truncate` is `true`, in which case the result stops at the shortest list.

Also: `array_zip`.

```sql
SELECT list_zip([1, 2], [3, 4], [5, 6]);
```

```text
[(1, 3, 5), (2, 4, 6)]
```

```sql
SELECT list_zip([1, 2], [3, 4], [5, 6, 7]);
```

```text
[(1, 3, 5), (2, 4, 6), (NULL, NULL, 7)]
```

```sql
SELECT list_zip([1, 2], [3, 4], [5, 6, 7], true);
```

```text
[(1, 3, 5), (2, 4, 6)]
```

## range

```text
range(stop BIGINT) → BIGINT[]
range(start TIMESTAMP WITH TIME ZONE, stop TIMESTAMP WITH TIME ZONE, step INTERVAL) → TIMESTAMP WITH TIME ZONE[]
range(start BIGINT, stop BIGINT) → BIGINT[]
range(start BIGINT, stop BIGINT, step BIGINT) → BIGINT[]
range(start TIMESTAMP, stop TIMESTAMP, step INTERVAL) → TIMESTAMP[]
```

Returns a list counting from `start` up to but not including `stop`, in increments of `step` (default 1). With one argument, counts from 0.

```sql
SELECT range(5, 1, -2);
```

```text,no-check
[5, 3]
```

## unpivot_list

```text
unpivot_list() → LIST
```

Builds a `LIST` from its arguments, like `list_value`. It is generated internally by `UNPIVOT` so that errors can point at the unpivoted columns.

```sql
SELECT unpivot_list('q1', 'q2');
```

```text
[q1, q2]
```
