@tool
extends VBoxContainer

const DEFAULT_BASE_URL := "https://assets.lofwyr.net"

var _url_input: LineEdit
var _search_input: LineEdit
var _category_opt: OptionButton
var _results_list: ItemList
var _info_label: RichTextLabel
var _import_btn: Button
var _status_label: Label

var _assets: Array = []
var _selected: Dictionary = {}
var _http_search: HTTPRequest
var _http_dl: HTTPRequest
var _dl_queue: Array = []
var _dl_total: int = 0


func _ready() -> void:
	size_flags_vertical = Control.SIZE_EXPAND_FILL
	custom_minimum_size = Vector2(280, 320)

	var url_row := HBoxContainer.new()
	_url_input = LineEdit.new()
	_url_input.text = DEFAULT_BASE_URL
	_url_input.size_flags_horizontal = Control.SIZE_EXPAND_FILL
	_url_input.placeholder_text = "https://assets.lofwyr.net"
	url_row.add_child(_url_input)
	add_child(url_row)

	var search_row := HBoxContainer.new()
	_search_input = LineEdit.new()
	_search_input.placeholder_text = "Search assets..."
	_search_input.size_flags_horizontal = Control.SIZE_EXPAND_FILL
	_search_input.text_submitted.connect(func(_t: String): _run_search())
	search_row.add_child(_search_input)

	_category_opt = OptionButton.new()
	_category_opt.add_item("All", 0)
	_category_opt.add_item("model", 1)
	_category_opt.add_item("audio", 2)
	_category_opt.add_item("texture", 3)
	_category_opt.add_item("shader", 4)
	_category_opt.item_selected.connect(func(_i: int): _run_search())
	search_row.add_child(_category_opt)

	var search_btn := Button.new()
	search_btn.text = "Search"
	search_btn.pressed.connect(_run_search)
	search_row.add_child(search_btn)
	add_child(search_row)

	_results_list = ItemList.new()
	_results_list.size_flags_vertical = Control.SIZE_EXPAND_FILL
	_results_list.item_selected.connect(_on_item_selected)
	add_child(_results_list)

	_info_label = RichTextLabel.new()
	_info_label.custom_minimum_size = Vector2(0, 90)
	_info_label.fit_content = false
	_info_label.bbcode_enabled = true
	add_child(_info_label)

	_import_btn = Button.new()
	_import_btn.text = "Import to res://assets/"
	_import_btn.disabled = true
	_import_btn.pressed.connect(_on_import_pressed)
	add_child(_import_btn)

	_status_label = Label.new()
	_status_label.text = "Ready"
	add_child(_status_label)

	_http_search = HTTPRequest.new()
	add_child(_http_search)
	_http_search.request_completed.connect(_on_search_completed)

	_http_dl = HTTPRequest.new()
	add_child(_http_dl)
	_http_dl.request_completed.connect(_on_dl_completed)

	_run_search()


func _base_url() -> String:
	return _url_input.text.strip_edges().trim_suffix("/")


func _run_search() -> void:
	var q := _search_input.text.strip_edges().uri_encode()
	var cat_idx := _category_opt.selected
	var cat := "" if cat_idx <= 0 else _category_opt.get_item_text(cat_idx)
	var url := "%s/api/assets?limit=100&q=%s" % [_base_url(), q]
	if cat != "":
		url += "&category=" + cat.uri_encode()
	_status_label.text = "Searching..."
	_http_search.cancel_request()
	var err := _http_search.request(url)
	if err != OK:
		_status_label.text = "Search error: %d" % err


func _on_search_completed(_result: int, response_code: int, _headers: PackedStringArray, body: PackedByteArray) -> void:
	if response_code != 200:
		_status_label.text = "HTTP %d" % response_code
		return
	var parsed = JSON.parse_string(body.get_string_from_utf8())
	if typeof(parsed) != TYPE_DICTIONARY or not parsed.has("assets"):
		_status_label.text = "Invalid response"
		return
	_assets = parsed["assets"]
	_results_list.clear()
	for a in _assets:
		var label := "[%s] %s (%s)" % [a.get("fileType", "?"), a.get("title", ""), a.get("pack", "")]
		_results_list.add_item(label)
	_status_label.text = "Found %d assets (showing %d)" % [int(parsed.get("total", _assets.size())), _assets.size()]


func _on_item_selected(index: int) -> void:
	if index < 0 or index >= _assets.size():
		return
	_selected = _assets[index]
	_import_btn.disabled = false
	var tags := ", ".join(_selected.get("tags", []))
	var lic := ", ".join(_selected.get("licenses", []))
	_info_label.text = "[b]%s[/b]\nPack: %s | Type: %s | License: %s\nTags: %s" % [
		_selected.get("title", ""),
		_selected.get("pack", ""),
		_selected.get("fileType", ""),
		lic,
		tags,
	]


func _on_import_pressed() -> void:
	if _selected.is_empty():
		return
	var file_url: String = _selected.get("fileUrl", "")
	if file_url.begins_with("/"):
		file_url = _base_url() + file_url
	var pack: String = _selected.get("pack", "imported").replace("/", "_")
	var fname: String = _selected.get("originalName", "asset.bin")
	var dest_dir := "res://assets/%s" % pack
	_dl_queue = [{
		"url": file_url,
		"dest": "%s/%s" % [dest_dir, fname],
		"is_gltf": _selected.get("fileType", "") == "gltf",
		"base_file_url": file_url.get_base_dir(),
		"dest_dir": dest_dir,
	}]
	_dl_total = 1
	_import_btn.disabled = true
	_next_download()


func _next_download() -> void:
	if _dl_queue.is_empty():
		_import_btn.disabled = false
		_status_label.text = "Imported %d file(s)!" % _dl_total
		EditorInterface.get_resource_filesystem().scan()
		return
	var item: Dictionary = _dl_queue[0]
	_status_label.text = "Downloading %s..." % item["dest"].get_file()
	var err := _http_dl.request(item["url"])
	if err != OK:
		_status_label.text = "Download error: %d" % err
		_import_btn.disabled = false


func _on_dl_completed(_result: int, response_code: int, _headers: PackedStringArray, body: PackedByteArray) -> void:
	var item: Dictionary = _dl_queue.pop_front()
	if response_code != 200:
		_status_label.text = "Download HTTP %d for %s" % [response_code, item["dest"].get_file()]
		_import_btn.disabled = false
		return

	var dest_path: String = item["dest"]
	DirAccess.make_dir_recursive_absolute(ProjectSettings.globalize_path(dest_path.get_base_dir()))
	var f := FileAccess.open(dest_path, FileAccess.WRITE)
	if f:
		f.store_buffer(body)
		f.close()

	# If this is a .gltf, also queue external .bin buffers and image URIs
	if item.get("is_gltf", false):
		var gltf_json = JSON.parse_string(body.get_string_from_utf8())
		if typeof(gltf_json) == TYPE_DICTIONARY:
			var base_u: String = item["base_file_url"]
			var dest_d: String = item["dest_dir"]
			for buf in gltf_json.get("buffers", []):
				var uri: String = buf.get("uri", "")
				if uri != "" and not uri.begins_with("data:"):
					_queue_relative_dep(base_u, dest_d, uri)
			for img in gltf_json.get("images", []):
				var uri: String = img.get("uri", "")
				if uri != "" and not uri.begins_with("data:"):
					_queue_relative_dep(base_u, dest_d, uri)

	_next_download()


func _queue_relative_dep(base_url: String, dest_dir: String, rel_uri: String) -> void:
	var dep_url := "%s/%s" % [base_url, rel_uri]
	var dep_dest := "%s/%s" % [dest_dir, rel_uri.simplify_path()]
	_dl_queue.append({
		"url": dep_url,
		"dest": dep_dest,
		"is_gltf": false,
		"base_file_url": base_url,
		"dest_dir": dest_dir,
	})
	_dl_total += 1
